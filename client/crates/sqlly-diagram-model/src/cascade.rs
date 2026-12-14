//! Deletion cascade previews.
//!
//! The spec's invariant: deleting columns or tables *previews* dependencies,
//! and the confirmed cascade is one atomic command with an explicit list of
//! affected objects. This module is the preview half — a pure function from
//! the current document and a set of removals to everything that would have
//! to go with them. The engine performs the actual cascade; undo restores
//! the same IDs because the committed operations name them explicitly.

use std::collections::{BTreeMap, BTreeSet};

use crate::document::{Diagram, NoteAnchor};
use crate::ids::{AreaId, ColumnId, ConstraintId, EntityId, IndexId, NoteId, RelationshipId};

/// One requested removal: a whole entity, or a single column of an entity.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum CascadeRemoval {
    /// Remove the entity and everything attached to it.
    Entity(EntityId),
    /// Remove one column from an entity that survives.
    Column {
        /// The entity losing a column.
        entity: EntityId,
        /// The column to remove.
        column: ColumnId,
    },
}

/// Everything a set of removals would take with them.
///
/// Object-ID vectors keep their entity's declared order (so a preview reads
/// the same way the inspector does); object-ID maps and the entity-less
/// vectors (`relationships`, `notes`, `areas`) are in ascending ID order.
/// Unknown IDs in `removals` are ignored, so a stale UI request cannot
/// fabricate preview rows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CascadePreview {
    /// Entities removed whole, mapped to their columns (in declared order).
    pub entities: BTreeMap<EntityId, Vec<ColumnId>>,
    /// Columns removed from entities that survive, mapped per entity (in
    /// declared order).
    pub columns: BTreeMap<EntityId, Vec<ColumnId>>,
    /// Constraints dropped, per owning entity.
    pub constraints: BTreeMap<EntityId, Vec<ConstraintId>>,
    /// Indexes dropped, per owning entity.
    pub indexes: BTreeMap<EntityId, Vec<IndexId>>,
    /// Relationships dropped: either endpoint removed, or every remaining
    /// pair would reference a removed column.
    pub relationships: Vec<RelationshipId>,
    /// Notes dropped: anchored to a removed entity or removed column.
    pub notes: Vec<NoteId>,
    /// Areas that would end up with no members and are dropped too.
    pub areas: Vec<AreaId>,
    /// Surviving child areas whose parent is being dropped, mapped to their
    /// new nearest surviving ancestor (or `None` when no ancestor survives).
    pub reparented_areas: BTreeMap<AreaId, Option<AreaId>>,
}

impl CascadePreview {
    /// True when nothing at all would be affected.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self == &Self::default()
    }
}

/// Computes what removing `removals` from `diagram` would take with it.
///
/// The preview is conservative by design: any constraint or index touching a
/// removed column is dropped — including foreign keys whose *referenced*
/// columns are removed, wherever the key record lives — and any relationship
/// with a pair referencing a removed column is dropped, because a composite
/// key missing one member is not a valid object to keep half of.
pub fn preview_cascade(diagram: &Diagram, removals: &[CascadeRemoval]) -> CascadePreview {
    let mut removed_entities: BTreeSet<EntityId> = BTreeSet::new();
    let mut removed_columns: BTreeMap<EntityId, BTreeSet<ColumnId>> = BTreeMap::new();

    for removal in removals {
        match removal {
            CascadeRemoval::Entity(entity_id) => {
                if diagram.entities.contains_key(entity_id) {
                    removed_entities.insert(*entity_id);
                }
            }
            CascadeRemoval::Column {
                entity: entity_id,
                column: column_id,
            } => {
                let is_real_column = diagram
                    .entities
                    .get(entity_id)
                    .is_some_and(|entity| entity.column_data.contains_key(column_id));
                if is_real_column {
                    removed_columns
                        .entry(*entity_id)
                        .or_default()
                        .insert(*column_id);
                }
            }
        }
    }

    let mut preview = CascadePreview::default();

    // Whole entities: every attached record goes with them.
    for entity_id in &removed_entities {
        let Some(entity) = diagram.entities.get(entity_id) else {
            continue;
        };
        preview.entities.insert(*entity_id, entity.columns.clone());
        preview
            .constraints
            .insert(*entity_id, entity.constraints.keys().copied().collect());
        preview
            .indexes
            .insert(*entity_id, entity.indexes.keys().copied().collect());
    }

    // Foreign keys on surviving entities that targeted a removed entity have
    // no target left, whatever else was removed; the same goes for keys whose
    // referenced columns are themselves removed.
    for (entity_id, entity) in &diagram.entities {
        if removed_entities.contains(entity_id) {
            continue;
        }
        let orphaned: Vec<ConstraintId> = entity
            .constraints
            .iter()
            .filter(|(_id, constraint)| {
                matches!(&constraint.kind, crate::document::ConstraintKind::ForeignKey { ref_entity, ref_columns, .. } if
                    removed_entities.contains(ref_entity)
                        || ref_columns.iter().any(|column_id| {
                            removed_columns
                                .get(ref_entity)
                                .is_some_and(|columns| columns.contains(column_id))
                        }))
            })
            .map(|(id, _)| *id)
            .collect();
        if !orphaned.is_empty() {
            preview
                .constraints
                .entry(*entity_id)
                .or_default()
                .extend(orphaned);
        }
    }

    // Columns on surviving entities, plus the constraints and indexes that
    // would lose a member.
    for (entity_id, column_ids) in &removed_columns {
        if removed_entities.contains(entity_id) {
            continue;
        }
        let Some(entity) = diagram.entities.get(entity_id) else {
            continue;
        };
        let removed: Vec<ColumnId> = entity
            .columns
            .iter()
            .filter(|column_id| column_ids.contains(column_id))
            .copied()
            .collect();
        if removed.is_empty() {
            continue;
        }
        preview.columns.insert(*entity_id, removed);
        let dropped_constraints: Vec<ConstraintId> = entity
            .constraints
            .iter()
            .filter(|(_id, constraint)| constraint.columns.iter().any(|c| column_ids.contains(c)))
            .map(|(id, _)| *id)
            .collect();
        // Merge with any entries the orphaned-FK pass already recorded.
        if !dropped_constraints.is_empty() {
            let existing = preview.constraints.remove(entity_id).unwrap_or_default();
            let merged: std::collections::BTreeSet<ConstraintId> =
                existing.into_iter().chain(dropped_constraints).collect();
            preview
                .constraints
                .insert(*entity_id, merged.into_iter().collect());
        }
        let column_uses = |index: &crate::document::Index| {
            index
                .keys
                .iter()
                .any(|key| key.column.is_some_and(|c| column_ids.contains(&c)))
                || index.includes.iter().any(|c| column_ids.contains(c))
        };
        let dropped_indexes: Vec<IndexId> = entity
            .indexes
            .iter()
            .filter(|(_id, index)| column_uses(index))
            .map(|(id, _)| *id)
            .collect();
        if !dropped_indexes.is_empty() {
            preview.indexes.insert(*entity_id, dropped_indexes);
        }
    }

    let column_gone = |entity_id: &EntityId, column_id: &ColumnId| {
        removed_entities.contains(entity_id)
            || removed_columns
                .get(entity_id)
                .is_some_and(|columns| columns.contains(column_id))
    };

    for (relationship_id, relationship) in &diagram.relationships {
        let endpoint_gone = removed_entities.contains(&relationship.source_entity)
            || removed_entities.contains(&relationship.target_entity);
        let pair_column_gone = relationship.column_pairs.iter().any(|(source, target)| {
            column_gone(&relationship.source_entity, source)
                || column_gone(&relationship.target_entity, target)
        });
        if endpoint_gone || pair_column_gone {
            preview.relationships.push(*relationship_id);
        }
    }

    for (note_id, note) in &diagram.notes {
        let anchored_to_removal = match note.anchor {
            Some(NoteAnchor::Entity(entity_id)) => removed_entities.contains(&entity_id),
            Some(NoteAnchor::Column(entity_id, column_id)) => column_gone(&entity_id, &column_id),
            None => false,
        };
        if anchored_to_removal {
            preview.notes.push(*note_id);
        }
    }

    let mut removed_areas: BTreeSet<AreaId> = BTreeSet::new();
    for (area_id, area) in &diagram.areas {
        let loses_all_members = !area.members.is_empty()
            && area
                .members
                .iter()
                .all(|member| removed_entities.contains(member));
        if loses_all_members {
            preview.areas.push(*area_id);
            removed_areas.insert(*area_id);
        }
    }

    // Any surviving area whose parent is scheduled for removal must be
    // reparented to its nearest surviving ancestor (or `None`) so deleting
    // the emptied parent never leaves a `DANGLING_AREA_PARENT`.
    for (area_id, area) in &diagram.areas {
        if removed_areas.contains(area_id) {
            continue;
        }
        if area
            .parent
            .is_some_and(|parent_id| removed_areas.contains(&parent_id))
        {
            let mut visited = BTreeSet::new();
            visited.insert(*area_id);
            let mut candidate = area.parent;
            while let Some(parent_id) = candidate {
                if !removed_areas.contains(&parent_id) {
                    break;
                }
                if !visited.insert(parent_id) {
                    candidate = None;
                    break;
                }
                candidate = diagram.areas.get(&parent_id).and_then(|a| a.parent);
            }
            preview.reparented_areas.insert(*area_id, candidate);
        }
    }

    preview
}
