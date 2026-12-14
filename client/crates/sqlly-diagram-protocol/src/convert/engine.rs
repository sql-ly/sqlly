//! Wire ⇄ engine conversions: command batches, operations, preconditions,
//! committed events and the `DiagramError` → `Rejection` mapping.
//!
//! The canonical `Operation` enum lives in `sqlly-diagram-engine`
//! (CONTRACTS.md); this module is the only place that maps it onto the
//! `wire::Operation` oneof. Every variant is a typed message — there is no
//! opaque SQL or JSON escape hatch on either side.
//!
//! # Identity is server-derived
//!
//! `engine::CommandBatch` carries an `actor`, but the wire `CommandBatch`
//! deliberately has no actor field: the room derives the principal from the
//! authenticated connection, never from client-supplied identity (Spec §5).
//! Encoding therefore *drops* the engine batch's actor, and decoding takes
//! the verified actor as an argument ([`command_batch_from_wire`]).
//!
//! # Engine payloads
//!
//! The engine crate's change-payload types (`ColumnPatch`, `IndexChange`,
//! `TypeChange`, `AreaChange`, `NoteChange`, `PresentationChange`,
//! `EntityPosition`, `ObjectId`) were reconciled against the real engine
//! crate: the masks, set/remove shapes and presentation maps below are the
//! engine's landed shapes (Spec §5 "distinguish unset from clear"). The
//! precondition field list delegates to `engine::fields` so the engine stays
//! the single owner of preconditionable fields.

use crate::convert::ids::{
    decode_coord, decode_id, decode_rgba, encode_id, encode_rgba, enum_from_raw,
};
use crate::convert::model as document_codec;
use crate::error::{ProtocolError, Result};
use crate::wire;
use sqlly_diagram_engine as engine;
use sqlly_diagram_model as model;

// ---------------------------------------------------------------------------
// CommandBatch
// ---------------------------------------------------------------------------

/// Encode an engine command batch for the wire. The actor is dropped: the
/// server derives it from the authenticated session, never from the payload.
pub fn command_batch_to_wire(batch: &engine::CommandBatch) -> Result<wire::CommandBatch> {
    let operations = batch
        .operations
        .iter()
        .map(operation_to_wire)
        .collect::<Result<Vec<_>>>()?;
    let preconditions = batch
        .preconditions
        .iter()
        .map(precondition_to_wire)
        .collect();
    Ok(wire::CommandBatch {
        diagram_id: encode_id(batch.diagram_id),
        command_id: encode_id(batch.command_id),
        base_revision: batch.base_revision,
        operations,
        preconditions,
    })
}

/// Decode a wire command batch into an engine batch, with the actor injected
/// from the authenticated session context.
pub fn command_batch_from_wire(
    batch: wire::CommandBatch,
    actor: model::ActorId,
) -> Result<engine::CommandBatch> {
    let operations = batch
        .operations
        .into_iter()
        .map(operation_from_wire)
        .collect::<Result<Vec<_>>>()?;
    let preconditions = batch
        .preconditions
        .into_iter()
        .map(precondition_from_wire)
        .collect::<Result<Vec<_>>>()?;
    Ok(engine::CommandBatch {
        diagram_id: decode_id(&batch.diagram_id, "diagram_id")?,
        command_id: decode_id(&batch.command_id, "command_id")?,
        actor,
        base_revision: batch.base_revision,
        operations,
        preconditions,
    })
}

// ---------------------------------------------------------------------------
// Precondition
// ---------------------------------------------------------------------------

impl TryFrom<&engine::Precondition> for wire::Precondition {
    type Error = ProtocolError;

    fn try_from(value: &engine::Precondition) -> Result<Self> {
        Ok(precondition_to_wire(value))
    }
}

impl TryFrom<wire::Precondition> for engine::Precondition {
    type Error = ProtocolError;

    fn try_from(value: wire::Precondition) -> Result<Self> {
        precondition_from_wire(value)
    }
}

impl TryFrom<&engine::CommittedEvent> for wire::CommittedBatch {
    type Error = ProtocolError;

    fn try_from(value: &engine::CommittedEvent) -> Result<Self> {
        committed_batch_to_wire(value)
    }
}

impl TryFrom<wire::CommittedBatch> for engine::CommittedEvent {
    type Error = ProtocolError;

    fn try_from(value: wire::CommittedBatch) -> Result<Self> {
        committed_batch_from_wire(value)
    }
}

impl TryFrom<&engine::CommandBatch> for wire::CommandBatch {
    type Error = ProtocolError;

    fn try_from(value: &engine::CommandBatch) -> Result<Self> {
        command_batch_to_wire(value)
    }
}

/// Encode a field-version precondition. `Precondition::field` is a
/// `&'static str` in the engine and a `string` on the wire.
pub fn precondition_to_wire(value: &engine::Precondition) -> wire::Precondition {
    wire::Precondition {
        object_id: encode_object_id(&value.object_id),
        field: value.field.to_owned(),
        expected_version: value.expected_version,
    }
}

/// Decode a precondition.
pub fn precondition_from_wire(value: wire::Precondition) -> Result<engine::Precondition> {
    Ok(engine::Precondition {
        object_id: decode_object_id(&value.object_id, "object_id")?,
        field: precondition_field(&value.field)?,
        expected_version: value.expected_version,
    })
}

/// Reconciled with the landed `engine::Precondition::field`: the engine owns
/// the closed `'static` field list (`engine::fields`), so the wire string is
/// looked up there instead of a protocol-side copy. Empty and unknown field
/// names are rejected explicitly.
fn precondition_field(field: &str) -> Result<&'static str> {
    if field.is_empty() {
        return Err(ProtocolError::InvalidField {
            field: "field",
            reason: "precondition field cannot be empty".into(),
        });
    }
    engine::fields::lookup(field).ok_or_else(|| ProtocolError::InvalidField {
        field: "field",
        reason: format!("unknown precondition field {field:?}"),
    })
}

/// ENGINE ADAPTATION: `engine::ObjectId` is a newtype over `uuid::Uuid`
/// (preconditions pin any object kind by raw ID).
pub(crate) fn encode_object_id(id: &engine::ObjectId) -> Vec<u8> {
    crate::convert::ids::encode_id(*id)
}

/// ENGINE ADAPTATION: see [`encode_object_id`].
pub(crate) fn decode_object_id(bytes: &[u8], field: &'static str) -> Result<engine::ObjectId> {
    let uuid = crate::uuid::uuid_from_bytes(bytes, field)?;
    Ok(engine::ObjectId::from(uuid))
}

// ---------------------------------------------------------------------------
// Operation
// ---------------------------------------------------------------------------

impl TryFrom<&engine::Operation> for wire::Operation {
    type Error = ProtocolError;

    fn try_from(value: &engine::Operation) -> Result<Self> {
        operation_to_wire(value)
    }
}

impl TryFrom<wire::Operation> for engine::Operation {
    type Error = ProtocolError;

    fn try_from(value: wire::Operation) -> Result<Self> {
        operation_from_wire(value)
    }
}

/// Encode one engine operation.
pub fn operation_to_wire(value: &engine::Operation) -> Result<wire::Operation> {
    let kind = match value {
        engine::Operation::CreateEntity(entity) => {
            wire::operation::Kind::CreateEntity(wire::Entity::try_from(entity)?)
        }
        engine::Operation::RenameEntity { id, name } => {
            wire::operation::Kind::RenameEntity(wire::RenameEntity {
                entity_id: encode_id(*id),
                name: name.clone(),
            })
        }
        engine::Operation::DeleteEntity { id, cascade } => {
            wire::operation::Kind::DeleteEntity(wire::DeleteEntity {
                entity_id: encode_id(*id),
                cascade: *cascade,
            })
        }
        engine::Operation::InsertColumn {
            entity,
            column,
            after,
        } => wire::operation::Kind::InsertColumn(wire::InsertColumn {
            entity_id: encode_id(*entity),
            column: Some(wire::Column::try_from(column)?),
            after_column_id: after.map(encode_id),
        }),
        engine::Operation::UpdateColumn { entity, id, patch } => {
            wire::operation::Kind::UpdateColumn(wire::UpdateColumn {
                entity_id: encode_id(*entity),
                column_id: encode_id(*id),
                patch: Some(column_patch_to_wire(patch)?),
            })
        }
        engine::Operation::DeleteColumn {
            entity,
            id,
            cascade,
        } => wire::operation::Kind::DeleteColumn(wire::DeleteColumn {
            entity_id: encode_id(*entity),
            column_id: encode_id(*id),
            cascade: *cascade,
        }),
        engine::Operation::MoveEntities(positions) => {
            wire::operation::Kind::MoveEntities(wire::MoveEntities {
                positions: positions
                    .iter()
                    .map(entity_position_to_wire)
                    .collect::<Result<Vec<_>>>()?,
            })
        }
        engine::Operation::CreateRelationship(relationship) => {
            wire::operation::Kind::CreateRelationship(wire::Relationship::try_from(relationship)?)
        }
        engine::Operation::UpdateRelationship(relationship) => {
            wire::operation::Kind::UpdateRelationship(wire::Relationship::try_from(relationship)?)
        }
        engine::Operation::DeleteRelationship(id) => {
            wire::operation::Kind::DeleteRelationship(wire::DeleteRelationship {
                relationship_id: encode_id(*id),
            })
        }
        engine::Operation::SetIndex(change) => {
            wire::operation::Kind::SetIndex(index_change_to_wire(change)?)
        }
        engine::Operation::SetConstraint(change) => {
            wire::operation::Kind::SetConstraint(constraint_change_to_wire(change)?)
        }
        engine::Operation::SetCustomType(change) => {
            wire::operation::Kind::SetCustomType(type_change_to_wire(change)?)
        }
        engine::Operation::SetArea(change) => {
            wire::operation::Kind::SetArea(area_change_to_wire(change)?)
        }
        engine::Operation::SetNote(change) => {
            wire::operation::Kind::SetNote(note_change_to_wire(change)?)
        }
        engine::Operation::SetPresentation(change) => {
            wire::operation::Kind::SetPresentation(presentation_change_to_wire(change)?)
        }
        engine::Operation::RenameDiagram(name) => {
            wire::operation::Kind::RenameDiagram(name.clone())
        }
        engine::Operation::SetSchema(change) => {
            wire::operation::Kind::SetSchema(schema_change_to_wire(change)?)
        }
        engine::Operation::UpdateEntity { id, patch } => {
            wire::operation::Kind::UpdateEntity(wire::UpdateEntity {
                entity_id: encode_id(*id),
                patch: Some(entity_patch_to_wire(patch)?),
            })
        }
        engine::Operation::ReorderColumns { entity, columns } => {
            wire::operation::Kind::ReorderColumns(wire::ReorderColumns {
                entity_id: encode_id(*entity),
                columns: columns.iter().map(|id| encode_id(*id)).collect(),
            })
        }
        engine::Operation::MoveArea { id, dx, dy } => {
            wire::operation::Kind::MoveArea(wire::MoveArea {
                area_id: encode_id(*id),
                dx: document_codec::coord_to_wire(dx.0, "dx")?,
                dy: document_codec::coord_to_wire(dy.0, "dy")?,
            })
        }
        engine::Operation::SetSource(change) => {
            wire::operation::Kind::SetSource(source_change_to_wire(change)?)
        }
        engine::Operation::SetExtension(change) => {
            wire::operation::Kind::SetExtension(extension_change_to_wire(change)?)
        }
    };
    Ok(wire::Operation { kind: Some(kind) })
}

/// Decode one wire operation. An operation whose variant did not survive
/// decoding (unknown variant from a newer peer) is an explicit error, never a
/// no-op.
pub fn operation_from_wire(value: wire::Operation) -> Result<engine::Operation> {
    match value.kind {
        Some(wire::operation::Kind::CreateEntity(entity)) => {
            Ok(engine::Operation::CreateEntity(entity.try_into()?))
        }
        Some(wire::operation::Kind::RenameEntity(rename)) => Ok(engine::Operation::RenameEntity {
            id: decode_id(&rename.entity_id, "entity_id")?,
            name: rename.name,
        }),
        Some(wire::operation::Kind::DeleteEntity(delete)) => Ok(engine::Operation::DeleteEntity {
            id: decode_id(&delete.entity_id, "entity_id")?,
            cascade: delete.cascade,
        }),
        Some(wire::operation::Kind::InsertColumn(insert)) => {
            let column: model::document::Column =
                document_codec::required_message(insert.column, "column")?.try_into()?;
            Ok(engine::Operation::InsertColumn {
                entity: decode_id(&insert.entity_id, "entity_id")?,
                column,
                after: match insert.after_column_id {
                    Some(bytes) => Some(decode_id(&bytes, "after_column_id")?),
                    None => None,
                },
            })
        }
        Some(wire::operation::Kind::UpdateColumn(update)) => {
            let patch = document_codec::required_message(update.patch, "patch")?;
            Ok(engine::Operation::UpdateColumn {
                entity: decode_id(&update.entity_id, "entity_id")?,
                id: decode_id(&update.column_id, "column_id")?,
                patch: column_patch_from_wire(patch)?,
            })
        }
        Some(wire::operation::Kind::DeleteColumn(delete)) => Ok(engine::Operation::DeleteColumn {
            entity: decode_id(&delete.entity_id, "entity_id")?,
            id: decode_id(&delete.column_id, "column_id")?,
            cascade: delete.cascade,
        }),
        Some(wire::operation::Kind::MoveEntities(move_entities)) => {
            let positions = move_entities
                .positions
                .into_iter()
                .map(entity_position_from_wire)
                .collect::<Result<Vec<_>>>()?;
            Ok(engine::Operation::MoveEntities(positions))
        }
        Some(wire::operation::Kind::CreateRelationship(relationship)) => Ok(
            engine::Operation::CreateRelationship(relationship.try_into()?),
        ),
        Some(wire::operation::Kind::UpdateRelationship(relationship)) => Ok(
            engine::Operation::UpdateRelationship(relationship.try_into()?),
        ),
        Some(wire::operation::Kind::DeleteRelationship(delete)) => {
            Ok(engine::Operation::DeleteRelationship(decode_id(
                &delete.relationship_id,
                "relationship_id",
            )?))
        }
        Some(wire::operation::Kind::SetIndex(change)) => {
            Ok(engine::Operation::SetIndex(index_change_from_wire(change)?))
        }
        Some(wire::operation::Kind::SetConstraint(change)) => Ok(engine::Operation::SetConstraint(
            constraint_change_from_wire(change)?,
        )),
        Some(wire::operation::Kind::SetCustomType(change)) => Ok(engine::Operation::SetCustomType(
            type_change_from_wire(change)?,
        )),
        Some(wire::operation::Kind::SetArea(change)) => {
            Ok(engine::Operation::SetArea(area_change_from_wire(change)?))
        }
        Some(wire::operation::Kind::SetNote(change)) => {
            Ok(engine::Operation::SetNote(note_change_from_wire(change)?))
        }
        Some(wire::operation::Kind::SetPresentation(change)) => Ok(
            engine::Operation::SetPresentation(presentation_change_from_wire(change)?),
        ),
        Some(wire::operation::Kind::RenameDiagram(name)) => {
            Ok(engine::Operation::RenameDiagram(name))
        }
        Some(wire::operation::Kind::SetSchema(change)) => Ok(engine::Operation::SetSchema(
            schema_change_from_wire(change)?,
        )),
        Some(wire::operation::Kind::UpdateEntity(update)) => {
            let patch = document_codec::required_message(update.patch, "patch")?;
            Ok(engine::Operation::UpdateEntity {
                id: decode_id(&update.entity_id, "entity_id")?,
                patch: entity_patch_from_wire(patch)?,
            })
        }
        Some(wire::operation::Kind::ReorderColumns(reorder)) => {
            Ok(engine::Operation::ReorderColumns {
                entity: decode_id(&reorder.entity_id, "entity_id")?,
                columns: document_codec::decode_id_list(&reorder.columns, "columns")?,
            })
        }
        Some(wire::operation::Kind::MoveArea(move_area)) => Ok(engine::Operation::MoveArea {
            id: decode_id(&move_area.area_id, "area_id")?,
            dx: decode_coord(move_area.dx, "dx")?,
            dy: decode_coord(move_area.dy, "dy")?,
        }),
        Some(wire::operation::Kind::SetSource(change)) => Ok(engine::Operation::SetSource(
            source_change_from_wire(change)?,
        )),
        Some(wire::operation::Kind::SetExtension(change)) => Ok(engine::Operation::SetExtension(
            extension_change_from_wire(change)?,
        )),
        // The variant was dropped in decode: a newer peer sent an operation
        // this build cannot represent. Reject explicitly (Spec §6.2).
        None => Err(ProtocolError::UnknownVariant {
            message: "Operation",
        }),
    }
}

// ---------------------------------------------------------------------------
// Change payloads — ENGINE ADAPTATION blocks
//
// The engine crate owns these types' definitions; the mapping below follows
// the Spec §5 patch semantics: explicit masks, unset ≠ clear.
// ---------------------------------------------------------------------------

/// ENGINE ADAPTATION: assumed `engine::EntityPosition { entity, position }`.
fn entity_position_to_wire(value: &engine::EntityPosition) -> Result<wire::EntityPosition> {
    Ok(wire::EntityPosition {
        entity_id: encode_id(value.entity),
        position: Some(wire::Point::try_from(&value.position)?),
    })
}

/// ENGINE ADAPTATION: see [`entity_position_to_wire`].
fn entity_position_from_wire(value: wire::EntityPosition) -> Result<engine::EntityPosition> {
    Ok(engine::EntityPosition {
        entity: decode_id(&value.entity_id, "entity_id")?,
        position: document_codec::required_message(value.position, "position")?.try_into()?,
    })
}

/// Reconciled with the landed `engine::ColumnPatch`: an explicit
/// `set_fields` mask plus one slot per field, exactly as the wire message
/// carries them.
fn column_patch_to_wire(value: &engine::ColumnPatch) -> Result<wire::ColumnPatch> {
    let set_fields = value
        .set_fields
        .iter()
        .map(|field| column_field_to_wire(*field) as i32)
        .collect();
    Ok(wire::ColumnPatch {
        set_fields,
        name: value.name.clone(),
        ordinal: value.ordinal,
        normalized_type: value.normalized_type.clone(),
        raw_type: value.raw_type.clone(),
        length: value.length,
        precision: value.precision,
        scale: value.scale,
        nullable: value.nullable,
        default_expr: value
            .default
            .as_ref()
            .map(wire::DefaultExpr::try_from)
            .transpose()?,
        generation: document_codec::generation_to_wire(value.generation),
        collation: value.collation.clone(),
        comment: value.comment.clone(),
    })
}

/// Reconciled with the landed `engine::ColumnPatch`; see
/// [`column_patch_to_wire`].
fn column_patch_from_wire(value: wire::ColumnPatch) -> Result<engine::ColumnPatch> {
    let mut set_fields = Vec::with_capacity(value.set_fields.len());
    for raw in value.set_fields {
        set_fields.push(column_field_from_wire(raw)?);
    }
    Ok(engine::ColumnPatch {
        set_fields,
        name: value.name,
        ordinal: value.ordinal,
        normalized_type: value.normalized_type,
        raw_type: value.raw_type,
        length: value.length,
        precision: value.precision,
        scale: value.scale,
        nullable: value.nullable,
        default: value
            .default_expr
            .map(model::DefaultExpr::try_from)
            .transpose()?,
        generation: document_codec::generation_from_wire(value.generation, "generation")?,
        collation: value.collation,
        comment: value.comment,
    })
}

/// Map the engine's column-field mask onto the wire enum.
fn column_field_to_wire(value: engine::ColumnField) -> wire::ColumnField {
    match value {
        engine::ColumnField::Name => wire::ColumnField::Name,
        engine::ColumnField::Ordinal => wire::ColumnField::Ordinal,
        engine::ColumnField::NormalizedType => wire::ColumnField::NormalizedType,
        engine::ColumnField::RawType => wire::ColumnField::RawType,
        engine::ColumnField::Length => wire::ColumnField::Length,
        engine::ColumnField::Precision => wire::ColumnField::Precision,
        engine::ColumnField::Scale => wire::ColumnField::Scale,
        engine::ColumnField::Nullable => wire::ColumnField::Nullable,
        engine::ColumnField::Default => wire::ColumnField::DefaultExpr,
        engine::ColumnField::Generation => wire::ColumnField::Generation,
        engine::ColumnField::Collation => wire::ColumnField::Collation,
        engine::ColumnField::Comment => wire::ColumnField::Comment,
    }
}

/// Decode a wire column-field mask entry; the zero sentinel and any unknown
/// value are rejected (the mask is a closed list).
fn column_field_from_wire(raw: i32) -> Result<engine::ColumnField> {
    Ok(
        match enum_from_raw::<wire::ColumnField>(raw, "set_fields")? {
            wire::ColumnField::Name => engine::ColumnField::Name,
            wire::ColumnField::Ordinal => engine::ColumnField::Ordinal,
            wire::ColumnField::NormalizedType => engine::ColumnField::NormalizedType,
            wire::ColumnField::RawType => engine::ColumnField::RawType,
            wire::ColumnField::Length => engine::ColumnField::Length,
            wire::ColumnField::Precision => engine::ColumnField::Precision,
            wire::ColumnField::Scale => engine::ColumnField::Scale,
            wire::ColumnField::Nullable => engine::ColumnField::Nullable,
            wire::ColumnField::DefaultExpr => engine::ColumnField::Default,
            wire::ColumnField::Generation => engine::ColumnField::Generation,
            wire::ColumnField::Collation => engine::ColumnField::Collation,
            wire::ColumnField::Comment => engine::ColumnField::Comment,
            wire::ColumnField::Unspecified => {
                return Err(ProtocolError::UnknownEnumValue {
                    field: "set_fields",
                    value: raw,
                });
            }
        },
    )
}

/// Reconciled with the landed `engine::IndexChange` set/remove shape, which
/// mirrors the wire `oneof change { Index set; bytes remove; }`.
fn index_change_to_wire(value: &engine::IndexChange) -> Result<wire::IndexChange> {
    let (entity_id, change) = match value {
        engine::IndexChange::Set { entity, index } => (
            encode_id(*entity),
            wire::index_change::Change::Set(wire::Index::try_from(index)?),
        ),
        engine::IndexChange::Remove { entity, id } => (
            encode_id(*entity),
            wire::index_change::Change::Remove(encode_id(*id)),
        ),
    };
    Ok(wire::IndexChange {
        entity_id,
        change: Some(change),
    })
}

/// Decode a wire index change; see [`index_change_to_wire`].
fn index_change_from_wire(value: wire::IndexChange) -> Result<engine::IndexChange> {
    let entity = decode_id(&value.entity_id, "entity_id")?;
    Ok(match value.change {
        Some(wire::index_change::Change::Set(index)) => engine::IndexChange::Set {
            entity,
            index: index.try_into()?,
        },
        Some(wire::index_change::Change::Remove(id)) => engine::IndexChange::Remove {
            entity,
            id: decode_id(&id, "remove")?,
        },
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "IndexChange.change",
            });
        }
    })
}

/// Same set/remove shape as [`index_change_to_wire`], over constraints.
fn constraint_change_to_wire(value: &engine::ConstraintChange) -> Result<wire::ConstraintChange> {
    let (entity_id, change) = match value {
        engine::ConstraintChange::Set { entity, constraint } => (
            encode_id(*entity),
            wire::constraint_change::Change::Set(wire::Constraint::try_from(constraint)?),
        ),
        engine::ConstraintChange::Remove { entity, id } => (
            encode_id(*entity),
            wire::constraint_change::Change::Remove(encode_id(*id)),
        ),
    };
    Ok(wire::ConstraintChange {
        entity_id,
        change: Some(change),
    })
}

/// Decode a wire constraint change; see [`constraint_change_to_wire`].
fn constraint_change_from_wire(value: wire::ConstraintChange) -> Result<engine::ConstraintChange> {
    let entity = decode_id(&value.entity_id, "entity_id")?;
    Ok(match value.change {
        Some(wire::constraint_change::Change::Set(constraint)) => engine::ConstraintChange::Set {
            entity,
            constraint: constraint.try_into()?,
        },
        Some(wire::constraint_change::Change::Remove(id)) => engine::ConstraintChange::Remove {
            entity,
            id: decode_id(&id, "remove")?,
        },
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "ConstraintChange.change",
            });
        }
    })
}

/// Diagram-level user-defined types: same oneof, no entity owner.
fn type_change_to_wire(value: &engine::TypeChange) -> Result<wire::TypeChange> {
    let change = match value {
        engine::TypeChange::Set(custom_type) => {
            wire::type_change::Change::Set(wire::CustomType::try_from(custom_type)?)
        }
        engine::TypeChange::Remove(id) => wire::type_change::Change::Remove(encode_id(*id)),
    };
    Ok(wire::TypeChange {
        change: Some(change),
    })
}

/// Decode a wire type change; see [`type_change_to_wire`].
fn type_change_from_wire(value: wire::TypeChange) -> Result<engine::TypeChange> {
    Ok(match value.change {
        Some(wire::type_change::Change::Set(custom_type)) => {
            engine::TypeChange::Set(custom_type.try_into()?)
        }
        Some(wire::type_change::Change::Remove(id)) => {
            engine::TypeChange::Remove(decode_id(&id, "remove")?)
        }
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "TypeChange.change",
            });
        }
    })
}

/// Diagram-level areas: same oneof, no entity owner.
fn area_change_to_wire(value: &engine::AreaChange) -> Result<wire::AreaChange> {
    let change = match value {
        engine::AreaChange::Set(area) => {
            wire::area_change::Change::Set(wire::Area::try_from(area)?)
        }
        engine::AreaChange::Remove(id) => wire::area_change::Change::Remove(encode_id(*id)),
    };
    Ok(wire::AreaChange {
        change: Some(change),
    })
}

/// Decode a wire area change; see [`area_change_to_wire`].
fn area_change_from_wire(value: wire::AreaChange) -> Result<engine::AreaChange> {
    Ok(match value.change {
        Some(wire::area_change::Change::Set(area)) => engine::AreaChange::Set(area.try_into()?),
        Some(wire::area_change::Change::Remove(id)) => {
            engine::AreaChange::Remove(decode_id(&id, "remove")?)
        }
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "AreaChange.change",
            });
        }
    })
}

/// Diagram-level notes: same oneof, no entity owner.
fn note_change_to_wire(value: &engine::NoteChange) -> Result<wire::NoteChange> {
    let change = match value {
        engine::NoteChange::Set(note) => {
            wire::note_change::Change::Set(wire::Note::try_from(note)?)
        }
        engine::NoteChange::Remove(id) => wire::note_change::Change::Remove(encode_id(*id)),
    };
    Ok(wire::NoteChange {
        change: Some(change),
    })
}

/// Decode a wire note change; see [`note_change_to_wire`].
fn note_change_from_wire(value: wire::NoteChange) -> Result<engine::NoteChange> {
    Ok(match value.change {
        Some(wire::note_change::Change::Set(note)) => engine::NoteChange::Set(note.try_into()?),
        Some(wire::note_change::Change::Remove(id)) => {
            engine::NoteChange::Remove(decode_id(&id, "remove")?)
        }
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "NoteChange.change",
            });
        }
    })
}

/// Reconciled with the landed `engine::PresentationChange`: plain maps over
/// `EntityId`/`RelationshipId` plus a replacement draw order — encoded as the
/// wire's sorted entry lists (same entries the canonical `DiagramLayout`
/// uses).
fn presentation_change_to_wire(
    value: &engine::PresentationChange,
) -> Result<wire::PresentationChange> {
    Ok(wire::PresentationChange {
        display_modes: value
            .display_modes
            .iter()
            .map(|(entity_id, mode)| wire::DisplayModeEntry {
                entity_id: encode_id(*entity_id),
                mode: document_codec::display_mode_to_wire(*mode) as i32,
            })
            .collect(),
        entity_colors: value
            .entity_colors
            .iter()
            .map(|(entity_id, color)| wire::EntityColorEntry {
                entity_id: encode_id(*entity_id),
                rgba: encode_rgba(color),
            })
            .collect(),
        edge_waypoints: value
            .edge_waypoints
            .iter()
            .map(
                |(relationship_id, points)| -> Result<wire::WaypointsEntry> {
                    Ok(wire::WaypointsEntry {
                        relationship_id: encode_id(*relationship_id),
                        points: points
                            .iter()
                            .map(wire::Point::try_from)
                            .collect::<Result<Vec<_>>>()?,
                    })
                },
            )
            .collect::<Result<Vec<_>>>()?,
        z_order: value.z_order.iter().map(|id| encode_id(*id)).collect(),
        sizes: value
            .sizes
            .iter()
            .map(|(entity_id, size)| -> Result<wire::SizeEntry> {
                Ok(wire::SizeEntry {
                    entity_id: encode_id(*entity_id),
                    size: Some(wire::Size::try_from(size)?),
                })
            })
            .collect::<Result<Vec<_>>>()?,
        clear_positions: value
            .clear_positions
            .iter()
            .map(|id| encode_id(*id))
            .collect(),
        clear_sizes: value.clear_sizes.iter().map(|id| encode_id(*id)).collect(),
        clear_display_modes: value
            .clear_display_modes
            .iter()
            .map(|id| encode_id(*id))
            .collect(),
        clear_entity_colors: value
            .clear_entity_colors
            .iter()
            .map(|id| encode_id(*id))
            .collect(),
        clear_edge_waypoints: value
            .clear_edge_waypoints
            .iter()
            .map(|id| encode_id(*id))
            .collect(),
        clear_z_order: value.clear_z_order,
    })
}

/// Decode a wire presentation patch; duplicate entries are rejected so a
/// re-encoding is canonical (see [`decode_entries`]).
fn presentation_change_from_wire(
    value: wire::PresentationChange,
) -> Result<engine::PresentationChange> {
    let display_modes = document_codec::decode_entries(
        value.display_modes,
        "display_modes",
        |entry: wire::DisplayModeEntry| {
            Ok((
                decode_id(&entry.entity_id, "entity_id")?,
                document_codec::display_mode_from_wire(entry.mode, "mode")?,
            ))
        },
    )?;
    let entity_colors = document_codec::decode_entries(
        value.entity_colors,
        "entity_colors",
        |entry: wire::EntityColorEntry| {
            Ok((
                decode_id(&entry.entity_id, "entity_id")?,
                decode_rgba(entry.rgba),
            ))
        },
    )?;
    let edge_waypoints = document_codec::decode_entries(
        value.edge_waypoints,
        "edge_waypoints",
        |entry: wire::WaypointsEntry| {
            let points = entry
                .points
                .into_iter()
                .map(model::Point::try_from)
                .collect::<Result<Vec<_>>>()?;
            Ok((
                decode_id(&entry.relationship_id, "relationship_id")?,
                points,
            ))
        },
    )?;
    let sizes = document_codec::decode_entries(value.sizes, "sizes", |entry: wire::SizeEntry| {
        let size: model::Size = document_codec::required_message(entry.size, "size")?.try_into()?;
        Ok((decode_id(&entry.entity_id, "entity_id")?, size))
    })?;
    let z_order = document_codec::decode_id_list(&value.z_order, "z_order")?;
    let clear_positions =
        document_codec::decode_id_list(&value.clear_positions, "clear_positions")?;
    let clear_sizes = document_codec::decode_id_list(&value.clear_sizes, "clear_sizes")?;
    let clear_display_modes =
        document_codec::decode_id_list(&value.clear_display_modes, "clear_display_modes")?;
    let clear_entity_colors =
        document_codec::decode_id_list(&value.clear_entity_colors, "clear_entity_colors")?;
    let clear_edge_waypoints =
        document_codec::decode_id_list(&value.clear_edge_waypoints, "clear_edge_waypoints")?;
    Ok(engine::PresentationChange {
        display_modes,
        entity_colors,
        edge_waypoints,
        z_order,
        sizes,
        clear_positions,
        clear_sizes,
        clear_display_modes,
        clear_entity_colors,
        clear_edge_waypoints,
        clear_z_order: value.clear_z_order,
    })
}

fn schema_change_to_wire(value: &engine::SchemaChange) -> Result<wire::SchemaChange> {
    let change = match value {
        engine::SchemaChange::Set(schema) => {
            wire::schema_change::Change::Set(wire::Schema::try_from(schema)?)
        }
        engine::SchemaChange::Remove(id) => wire::schema_change::Change::Remove(encode_id(*id)),
    };
    Ok(wire::SchemaChange {
        change: Some(change),
    })
}

fn schema_change_from_wire(value: wire::SchemaChange) -> Result<engine::SchemaChange> {
    Ok(match value.change {
        Some(wire::schema_change::Change::Set(schema)) => {
            engine::SchemaChange::Set(schema.try_into()?)
        }
        Some(wire::schema_change::Change::Remove(id)) => {
            engine::SchemaChange::Remove(decode_id(&id, "remove")?)
        }
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "SchemaChange.change",
            });
        }
    })
}

fn entity_field_to_wire(value: engine::EntityField) -> wire::EntityField {
    match value {
        engine::EntityField::Schema => wire::EntityField::Schema,
        engine::EntityField::Kind => wire::EntityField::Kind,
        engine::EntityField::Comment => wire::EntityField::Comment,
        engine::EntityField::Definition => wire::EntityField::Definition,
        engine::EntityField::SourceIdentity => wire::EntityField::SourceIdentity,
    }
}

fn entity_field_from_wire(raw: i32) -> Result<engine::EntityField> {
    Ok(
        match enum_from_raw::<wire::EntityField>(raw, "set_fields")? {
            wire::EntityField::Schema => engine::EntityField::Schema,
            wire::EntityField::Kind => engine::EntityField::Kind,
            wire::EntityField::Comment => engine::EntityField::Comment,
            wire::EntityField::Definition => engine::EntityField::Definition,
            wire::EntityField::SourceIdentity => engine::EntityField::SourceIdentity,
            wire::EntityField::Unspecified => {
                return Err(ProtocolError::UnknownEnumValue {
                    field: "set_fields",
                    value: raw,
                });
            }
        },
    )
}

fn entity_patch_to_wire(value: &engine::EntityPatch) -> Result<wire::EntityPatch> {
    Ok(wire::EntityPatch {
        set_fields: value
            .set_fields
            .iter()
            .map(|f| entity_field_to_wire(*f) as i32)
            .collect(),
        schema: value.schema.map(encode_id),
        kind: value
            .kind
            .map(|k| document_codec::entity_kind_to_wire(k) as i32),
        comment: value.comment.clone(),
        definition: value.definition.clone(),
        source_identity: value
            .source_identity
            .as_ref()
            .map(wire::SourceIdentity::try_from)
            .transpose()?,
    })
}

fn entity_patch_from_wire(value: wire::EntityPatch) -> Result<engine::EntityPatch> {
    let mut set_fields = Vec::with_capacity(value.set_fields.len());
    for raw in value.set_fields {
        set_fields.push(entity_field_from_wire(raw)?);
    }
    let schema = match value.schema {
        Some(bytes) => Some(decode_id(&bytes, "schema")?),
        None => None,
    };
    let kind = match value.kind {
        Some(raw) => Some(document_codec::entity_kind_from_wire(raw, "kind")?),
        None => None,
    };
    let source_identity = value
        .source_identity
        .map(model::SourceIdentity::try_from)
        .transpose()?;
    Ok(engine::EntityPatch {
        set_fields,
        schema,
        kind,
        comment: value.comment,
        definition: value.definition,
        source_identity,
    })
}

fn source_change_to_wire(value: &engine::SourceChange) -> Result<wire::SourceChange> {
    let change = match value {
        engine::SourceChange::Set { id, source } => {
            wire::source_change::Change::Set(wire::SourceEntry {
                id: encode_id(*id),
                value: Some(wire::SourceDescriptor::try_from(source)?),
            })
        }
        engine::SourceChange::Remove(id) => wire::source_change::Change::Remove(encode_id(*id)),
    };
    Ok(wire::SourceChange {
        change: Some(change),
    })
}

fn source_change_from_wire(value: wire::SourceChange) -> Result<engine::SourceChange> {
    Ok(match value.change {
        Some(wire::source_change::Change::Set(entry)) => engine::SourceChange::Set {
            id: decode_id(&entry.id, "id")?,
            source: document_codec::required_message(entry.value, "value")?.try_into()?,
        },
        Some(wire::source_change::Change::Remove(id)) => {
            engine::SourceChange::Remove(decode_id(&id, "remove")?)
        }
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "SourceChange.change",
            });
        }
    })
}

fn extension_change_to_wire(value: &engine::ExtensionChange) -> Result<wire::ExtensionChange> {
    let change = match value {
        engine::ExtensionChange::Set {
            namespace,
            key,
            value,
        } => {
            let value_json =
                serde_json::to_vec(value).map_err(|err| ProtocolError::InvalidField {
                    field: "value_json",
                    reason: format!("extension {namespace}/{key} is not serializable: {err}"),
                })?;
            if value_json.len() > model::extensions::MAX_VALUE_BYTES {
                return Err(ProtocolError::TooLarge {
                    message: "ExtensionSet.value_json",
                    limit: model::extensions::MAX_VALUE_BYTES,
                    actual: value_json.len(),
                });
            }
            wire::extension_change::Change::Set(wire::ExtensionSet {
                namespace: namespace.clone(),
                key: key.clone(),
                value_json,
            })
        }
        engine::ExtensionChange::Remove { namespace, key } => {
            wire::extension_change::Change::Remove(wire::ExtensionRemove {
                namespace: namespace.clone(),
                key: key.clone(),
            })
        }
    };
    Ok(wire::ExtensionChange {
        change: Some(change),
    })
}

fn extension_change_from_wire(value: wire::ExtensionChange) -> Result<engine::ExtensionChange> {
    Ok(match value.change {
        Some(wire::extension_change::Change::Set(set)) => {
            if set.value_json.len() > model::extensions::MAX_VALUE_BYTES {
                return Err(ProtocolError::TooLarge {
                    message: "ExtensionSet.value_json",
                    limit: model::extensions::MAX_VALUE_BYTES,
                    actual: set.value_json.len(),
                });
            }
            let json: serde_json::Value =
                serde_json::from_slice(&set.value_json).map_err(|err| {
                    ProtocolError::InvalidField {
                        field: "value_json",
                        reason: format!(
                            "extension {}/{} is not valid JSON: {err}",
                            set.namespace, set.key
                        ),
                    }
                })?;
            engine::ExtensionChange::Set {
                namespace: set.namespace,
                key: set.key,
                value: json,
            }
        }
        Some(wire::extension_change::Change::Remove(rem)) => engine::ExtensionChange::Remove {
            namespace: rem.namespace,
            key: rem.key,
        },
        None => {
            return Err(ProtocolError::UnknownVariant {
                message: "ExtensionChange.change",
            });
        }
    })
}

// ---------------------------------------------------------------------------
// Committed events
// ---------------------------------------------------------------------------

/// Encode a committed event for the wire (`CommittedBatch`). `state_hash` is
/// always the 32-byte canonical SHA-256 hash of the post-commit diagram state.
pub fn committed_batch_to_wire(value: &engine::CommittedEvent) -> Result<wire::CommittedBatch> {
    let operations = value
        .operations
        .iter()
        .map(operation_to_wire)
        .collect::<Result<Vec<_>>>()?;
    Ok(wire::CommittedBatch {
        revision: value.revision,
        command_id: encode_id(value.command_id),
        actor_id: encode_id(value.actor),
        operations,
        state_hash: crate::uuid::hash_to_bytes(&value.state_hash),
    })
}

/// Decode a committed event. Requires `state_hash` to be exactly 32 bytes.
pub fn committed_batch_from_wire(value: wire::CommittedBatch) -> Result<engine::CommittedEvent> {
    let operations = value
        .operations
        .into_iter()
        .map(operation_from_wire)
        .collect::<Result<Vec<_>>>()?;
    Ok(engine::CommittedEvent {
        revision: value.revision,
        command_id: decode_id(&value.command_id, "command_id")?,
        actor: decode_id(&value.actor_id, "actor_id")?,
        operations,
        state_hash: crate::uuid::hash_from_bytes(&value.state_hash, "state_hash")?,
    })
}

// ---------------------------------------------------------------------------
// Rejection mapping
// ---------------------------------------------------------------------------

/// Map an engine error onto the wire `Rejection`, preserving every
/// `DiagramError` variant's exact error code, offending object IDs, current
/// revision (where applicable), conflicting field `current_value` (Spec §5.1),
/// and validator diagnostics.
pub fn rejection_from_error(error: &engine::DiagramError) -> wire::Rejection {
    let mut rejection = wire::Rejection {
        code: error_code_from_engine(error) as i32,
        message: error.to_string(),
        ..wire::Rejection::default()
    };
    match error {
        engine::DiagramError::DiagramMismatch {
            batch_diagram,
            state_diagram,
        } => {
            rejection.object_ids = vec![encode_id(*batch_diagram), encode_id(*state_diagram)];
        }
        engine::DiagramError::RevisionConflict {
            current_revision, ..
        } => {
            rejection.current_revision = *current_revision;
        }
        engine::DiagramError::PreconditionFailed {
            object,
            current_value,
            ..
        } => {
            rejection.object_ids = vec![encode_object_id(object)];
            rejection.current_value = current_value.clone();
        }
        engine::DiagramError::DuplicateCommand { command_id } => {
            rejection.object_ids = vec![encode_id(*command_id)];
        }
        engine::DiagramError::NotFound { object, .. }
        | engine::DiagramError::AlreadyExists { object, .. } => {
            rejection.object_ids = vec![encode_object_id(object)];
        }
        engine::DiagramError::Validation(diagnostics) => {
            rejection.diagnostics = diagnostics.iter().map(diagnostic_to_wire).collect();
            rejection.object_ids = diagnostics
                .iter()
                .filter_map(|d| d.subject.as_ref().map(subject_object_bytes))
                .collect();
        }
        engine::DiagramError::CorruptHistory { at_revision, .. } => {
            rejection.current_revision = *at_revision;
        }
        engine::DiagramError::UnknownPreconditionField(_)
        | engine::DiagramError::EmptyBatch
        | engine::DiagramError::EmptyChange { .. }
        | engine::DiagramError::InvalidOperation(_)
        | engine::DiagramError::UnknownOperation => {}
    }
    rejection
}

fn subject_object_bytes(subject: &model::SubjectId) -> Vec<u8> {
    use model::SubjectId as S;
    match subject {
        S::Diagram(id) => encode_id(*id),
        S::Source(id) => encode_id(*id),
        S::Schema(id) => encode_id(*id),
        S::Entity(id) => encode_id(*id),
        S::Column(id) => encode_id(*id),
        S::Constraint(id) => encode_id(*id),
        S::Index(id) => encode_id(*id),
        S::Type(id) => encode_id(*id),
        S::Area(id) => encode_id(*id),
        S::Note(id) => encode_id(*id),
        S::Relationship(id) => encode_id(*id),
    }
}

/// Maps every `engine::DiagramError` variant directly onto its dedicated wire
/// `ErrorCode` without collapsing specific errors to `Internal`.
fn error_code_from_engine(error: &engine::DiagramError) -> wire::ErrorCode {
    match error {
        engine::DiagramError::DiagramMismatch { .. } => wire::ErrorCode::DiagramMismatch,
        engine::DiagramError::RevisionConflict { .. } => wire::ErrorCode::RevisionConflict,
        engine::DiagramError::PreconditionFailed { .. } => wire::ErrorCode::PreconditionFailed,
        engine::DiagramError::UnknownPreconditionField(_) => {
            wire::ErrorCode::UnknownPreconditionField
        }
        engine::DiagramError::DuplicateCommand { .. } => wire::ErrorCode::DuplicateCommand,
        engine::DiagramError::EmptyBatch => wire::ErrorCode::EmptyBatch,
        engine::DiagramError::EmptyChange { .. } => wire::ErrorCode::EmptyChange,
        engine::DiagramError::NotFound { .. } => wire::ErrorCode::NotFound,
        engine::DiagramError::AlreadyExists { .. } => wire::ErrorCode::AlreadyExists,
        engine::DiagramError::InvalidOperation(_) => wire::ErrorCode::InvalidOperation,
        engine::DiagramError::UnknownOperation => wire::ErrorCode::UnknownOperation,
        engine::DiagramError::Validation(_) => wire::ErrorCode::ValidationFailed,
        engine::DiagramError::CorruptHistory { .. } => wire::ErrorCode::CorruptHistory,
    }
}

/// Encode a model validation diagnostic.
///
/// There is deliberately no inverse: diagnostics travel server → client for
/// display and rejection UX, and a client never feeds them back into the
/// engine — the engine's `Diagnostic.code` is a `&'static str` drawn from the
/// model's closed `codes` module, which wire text has no authority to
/// reconstruct.
pub fn diagnostic_to_wire(value: &model::Diagnostic) -> wire::Diagnostic {
    wire::Diagnostic {
        severity: match value.severity {
            model::Severity::Warning => wire::DiagnosticSeverity::Warning as i32,
            model::Severity::Error => wire::DiagnosticSeverity::Error as i32,
        },
        code: value.code.to_owned(),
        message: value.message.clone(),
        subject: value.subject.as_ref().map(subject_to_wire),
    }
}

/// Encode a model `SubjectId`.
pub fn subject_to_wire(value: &model::SubjectId) -> wire::Subject {
    use model::SubjectId as S;
    let kind = match value {
        S::Diagram(id) => wire::subject::Kind::Diagram(encode_id(*id)),
        S::Source(id) => wire::subject::Kind::Source(encode_id(*id)),
        S::Schema(id) => wire::subject::Kind::Schema(encode_id(*id)),
        S::Entity(id) => wire::subject::Kind::Entity(encode_id(*id)),
        S::Column(id) => wire::subject::Kind::Column(encode_id(*id)),
        S::Constraint(id) => wire::subject::Kind::Constraint(encode_id(*id)),
        S::Index(id) => wire::subject::Kind::Index(encode_id(*id)),
        S::Type(id) => wire::subject::Kind::TypeId(encode_id(*id)),
        S::Area(id) => wire::subject::Kind::Area(encode_id(*id)),
        S::Note(id) => wire::subject::Kind::Note(encode_id(*id)),
        S::Relationship(id) => wire::subject::Kind::Relationship(encode_id(*id)),
    };
    wire::Subject { kind: Some(kind) }
}

/// Decode a wire subject back into the model type.
pub fn subject_from_wire(value: wire::Subject) -> Result<model::SubjectId> {
    use model::SubjectId as S;
    Ok(match value.kind {
        Some(wire::subject::Kind::Diagram(bytes)) => S::Diagram(decode_id(&bytes, "diagram")?),
        Some(wire::subject::Kind::Source(bytes)) => S::Source(decode_id(&bytes, "source")?),
        Some(wire::subject::Kind::Schema(bytes)) => S::Schema(decode_id(&bytes, "schema")?),
        Some(wire::subject::Kind::Entity(bytes)) => S::Entity(decode_id(&bytes, "entity")?),
        Some(wire::subject::Kind::Column(bytes)) => S::Column(decode_id(&bytes, "column")?),
        Some(wire::subject::Kind::Constraint(bytes)) => {
            S::Constraint(decode_id(&bytes, "constraint")?)
        }
        Some(wire::subject::Kind::Index(bytes)) => S::Index(decode_id(&bytes, "index")?),
        Some(wire::subject::Kind::TypeId(bytes)) => S::Type(decode_id(&bytes, "type_id")?),
        Some(wire::subject::Kind::Area(bytes)) => S::Area(decode_id(&bytes, "area")?),
        Some(wire::subject::Kind::Note(bytes)) => S::Note(decode_id(&bytes, "note")?),
        Some(wire::subject::Kind::Relationship(bytes)) => {
            S::Relationship(decode_id(&bytes, "relationship")?)
        }
        None => return Err(ProtocolError::UnknownVariant { message: "Subject" }),
    })
}
