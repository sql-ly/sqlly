//! Three-way refresh merge (Spec §8 "Refresh and merge").
//!
//! Inputs: the import baseline (the [`ImportResult`] captured at import
//! time, carrying its snapshot fingerprint), a fresh introspection result
//! from the same source, and the current diagram with the user's edits.
//! Output: a deterministic [`RefreshPlan`] — additions, removals (with
//! cascade previews from [`sqlly_diagram_model::preview_cascade`]), field
//! updates, moves, renames and conflicts. Nothing is applied: the caller
//! translates the plan into engine commands (Spec §8: "apply a single
//! atomic batch").
//!
//! Matching rules from the spec: identity is the qualified name (folded
//! under the dialect's identifier policy) plus, when the provider supplies
//! one, the provider's stable id; renames are **never inferred** from
//! similar names — they enter only through explicit [`RenameMapping`]s,
//! which the UI offers when identity is ambiguous. User-created objects
//! (no `source_identity` for this source) are design-only and preserved.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use serde::{Deserialize, Serialize};
use sqlly_diagram_model::{
    AreaId, CascadePreview, ColumnId, Constraint as DiagramConstraint, ConstraintId, Diagram,
    Dialect, Entity as DiagramEntity, EntityId, IndexId, NoteAnchor, NoteId, Provenance,
    RelationshipId, SourceId, TypeId,
};

use crate::dto::{
    ImportedColumn, ImportedConstraint, ImportedCustomType, ImportedIndex, ImportedPlaceholder,
    ImportedTable, ImportedView,
};
use crate::result::{DiagnosticSeverity, ImportDiagnostic, ImportDiagnostics, ImportResult};

/// What wins when the source and the diagram disagree about an imported
/// object — the keep-local-edits / take-source / ask knobs.
#[derive(
    Copy, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum EditPolicy {
    /// Local edits survive: contested fields keep the diagram's values;
    /// source changes to unedited fields still apply.
    KeepLocalEdits,
    /// The source wins: source changes apply even over local edits; the
    /// conflicts list still records what was overridden.
    TakeSource,
    /// Decide per object: every contested object becomes a conflict entry
    /// with [`ConflictResolution::Pending`] for the UI to resolve.
    #[default]
    Ask,
}

/// Refresh behavior knobs.
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub struct RefreshPolicy {
    /// How disagreements between source and diagram are resolved.
    pub edits: EditPolicy,
}

/// An explicit, user-provided rename mapping (`from` = baseline qualified
/// name, `to` = current qualified name). Spec §8: "Do not infer a rename
/// solely from similar column names; offer explicit user mapping when
/// identity is ambiguous."
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RenameMapping {
    /// Qualified name in the baseline.
    pub from: String,
    /// Qualified name in the current result.
    pub to: String,
}

/// The refresh request: baseline snapshot, fresh result, diagram, policy.
#[derive(Clone, Debug)]
pub struct RefreshInput<'a> {
    /// The model source id the imported entities carry in their
    /// `source_identity` — which source this refresh targets.
    pub source: SourceId,
    /// Dialect of the source; drives identifier folding for all matching.
    pub dialect: Dialect,
    /// The import-time snapshot (its `snapshot_fingerprint` is the
    /// imported-at-v1 fingerprint).
    pub baseline: &'a ImportResult,
    /// The fresh introspection result.
    pub current: &'a ImportResult,
    /// The diagram as the user edited it.
    pub diagram: &'a Diagram,
    /// Resolution policy.
    pub policy: RefreshPolicy,
    /// Explicit rename mappings offered by the user; never inferred.
    pub renames: Vec<RenameMapping>,
}

/// The kind of a planned addition.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AddedKind {
    /// A base table.
    Table,
    /// A plain view.
    View,
    /// A materialized view.
    MaterializedView,
    /// A user-defined type.
    CustomType,
    /// A boundary placeholder.
    Placeholder,
}

/// A source object the diagram does not have yet.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Addition {
    /// Qualified name in the current result.
    pub qualified_name: String,
    /// What kind of object it is.
    pub kind: AddedKind,
    /// When the diagram holds an external placeholder under this name, the
    /// addition fills it in place — the entity id is named so the caller
    /// converts the placeholder instead of adding a duplicate.
    pub fills_placeholder: Option<EntityId>,
}

/// What a removal removes: a whole entity, a column of a surviving
/// entity, or a user-defined type record.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum RemovalTarget {
    /// The whole entity.
    Entity {
        /// The diagram entity to remove.
        entity: EntityId,
    },
    /// One column of a surviving entity.
    Column {
        /// The entity losing the column.
        entity: EntityId,
        /// The column to remove.
        column: ColumnId,
        /// The column's name in the diagram.
        name: String,
    },
    /// A user-defined type record.
    CustomType {
        /// The diagram's type record to remove.
        type_id: TypeId,
    },
}

/// A source deletion the plan would apply. Not a wire type — the model's
/// `CascadePreview` carries no serde impl, and the plan is consumed
/// in-process by the engine.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Removal {
    /// What is removed.
    pub target: RemovalTarget,
    /// Qualified name of the owning entity.
    pub qualified_name: String,
    /// Everything [`preview_cascade`] says would go with the removal —
    /// including user-added columns of a deleted entity, so the UI can
    /// show exactly what the deletion costs.
    pub cascade: CascadePreview,
    /// True when the policy kept the object locally despite the source
    /// deletion (`KeepLocalEdits` on an edited object): the caller must
    /// **not** apply this removal; the entry plus its cascade preview is
    /// information. This is how user-added columns on an imported entity
    /// survive where the policy allows.
    pub kept_local: bool,
}

/// What an update applies to. Diagram custom types carry no
/// `source_identity`, so type updates are matched by name.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateTarget {
    /// An entity (table, view or placeholder) in the diagram.
    Entity(EntityId),
    /// A user-defined type record, by qualified name.
    CustomType(String),
}

/// A field changed on the source side of an object.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Update {
    /// What the update applies to.
    pub target: UpdateTarget,
    /// Qualified name of the object.
    pub qualified_name: String,
    /// Column name, when this is a column-level update.
    pub column: Option<String>,
    /// Which field changed.
    pub field: UpdateField,
    /// The old value rendered as text (absent values render as `<absent>`,
    /// additions carry `None`).
    pub from: Option<String>,
    /// The new value rendered as text (`None` for removals).
    pub to: Option<String>,
}

/// Which field of an imported object changed.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UpdateField {
    /// A column the source added.
    ColumnAdded,
    /// Column normalized type.
    ColumnType,
    /// Column vendor type string.
    ColumnRawType,
    /// Column length.
    ColumnLength,
    /// Column precision.
    ColumnPrecision,
    /// Column scale.
    ColumnScale,
    /// Column nullability.
    ColumnNullable,
    /// Column default.
    ColumnDefault,
    /// Column identity/generated classification.
    ColumnGeneration,
    /// Column collation.
    ColumnCollation,
    /// Column comment.
    ColumnComment,
    /// Entity, table or view comment.
    EntityComment,
    /// View SQL definition.
    ViewDefinition,
    /// View dependency list.
    ViewDependencies,
    /// A constraint appeared.
    ConstraintAdded,
    /// A constraint changed (detail names what).
    ConstraintChanged,
    /// A constraint disappeared.
    ConstraintRemoved,
    /// An index appeared.
    IndexAdded,
    /// An index changed (detail names what).
    IndexChanged,
    /// An index disappeared.
    IndexRemoved,
    /// A user-defined type's definition changed.
    TypeDefinition,
    /// A user-defined type's dependency list changed.
    TypeDependencies,
    /// A placeholder's referencing objects changed.
    PlaceholderReferencedBy,
}

/// A positional change: a table moved schemas, or a column moved in
/// ordinal order.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MoveKind {
    /// The source moved the table to another schema.
    Schema {
        /// Old schema (absent for flat engines).
        from: Option<String>,
        /// New schema.
        to: Option<String>,
    },
    /// A column changed position.
    ColumnReorder {
        /// The column's name.
        column: String,
        /// Old ordinal.
        from: u32,
        /// New ordinal.
        to: u32,
    },
}

/// A planned move.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Move {
    /// The diagram entity the move applies to.
    pub entity: EntityId,
    /// Qualified name of the entity.
    pub qualified_name: String,
    /// What moved.
    pub kind: MoveKind,
}

/// A rename applied through an explicit user mapping.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Rename {
    /// Baseline qualified name.
    pub old_qualified_name: String,
    /// Current qualified name.
    pub new_qualified_name: String,
    /// The diagram entity being renamed.
    pub entity: EntityId,
}

/// What kind of disagreement a conflict records.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictKind {
    /// The object changed on both sides (detail names the fields).
    SourceAndLocalChanged,
    /// The source deleted an object the diagram has local edits on.
    SourceDeleted,
    /// The source added an object whose name collides with a local
    /// entity (design-only objects are never removed by a refresh; the
    /// caller decides how to surface the duplicate).
    NameCollision,
}

/// How the plan resolves a conflict under its policy.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictResolution {
    /// `KeepLocalEdits`: local state wins; updates are not planned for the
    /// contested fields.
    KeepLocal,
    /// `TakeSource`: source state wins; the contested updates are planned
    /// and the conflict records what was overridden.
    TakeSource,
    /// `Ask`: nothing decided — the UI resolves per object/field
    /// (Spec §8: "Let users accept per object/field or all non-conflicting
    /// changes").
    Pending,
}

/// A contested object.
#[derive(Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub struct Conflict {
    /// Qualified name of the object.
    pub qualified_name: String,
    /// The diagram entity, when one exists.
    pub entity: Option<EntityId>,
    /// What kind of disagreement this is.
    pub kind: ConflictKind,
    /// How the policy resolves it.
    pub resolution: ConflictResolution,
    /// Human-readable detail (which fields, which sides).
    pub detail: String,
}

/// The deterministic output of [`plan_refresh`]. Not a wire type —
/// removals embed the model's `CascadePreview` (no serde), and the plan
/// is consumed in-process by the engine.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct RefreshPlan {
    /// The source this plan refreshes.
    pub source: SourceId,
    /// Fingerprint of the baseline snapshot.
    pub baseline_fingerprint: [u8; 32],
    /// Fingerprint of the current snapshot.
    pub current_fingerprint: [u8; 32],
    /// Objects with no source drift and no local edits.
    pub unchanged: usize,
    /// Objects with local edits but no source drift — nothing to plan,
    /// counted for the report.
    pub local_only: usize,
    /// Source objects to add.
    pub additions: Vec<Addition>,
    /// Source deletions (with cascade previews; `kept_local` entries are
    /// informational).
    pub removals: Vec<Removal>,
    /// Source field changes to apply.
    pub updates: Vec<Update>,
    /// Positional changes.
    pub moves: Vec<Move>,
    /// User-mapped renames.
    pub renames: Vec<Rename>,
    /// Contested objects, always recorded under every policy (with the
    /// policy's resolution attached).
    pub conflicts: Vec<Conflict>,
    /// Diagnostics with object provenance (unused mappings, identities
    /// that vanished, source mismatches).
    pub diagnostics: ImportDiagnostics,
}

impl RefreshPlan {
    /// True when applying this plan would change nothing — repeated
    /// identical refresh is a no-op (Spec §8).
    #[must_use]
    pub fn is_noop(&self) -> bool {
        self.additions.is_empty()
            && self.removals.is_empty()
            && self.updates.is_empty()
            && self.moves.is_empty()
            && self.renames.is_empty()
            && self.conflicts.is_empty()
            && self.diagnostics.is_empty()
    }
}

/// Computes the refresh plan. Pure and deterministic: same inputs, same
/// plan, every time.
#[must_use]
pub fn plan_refresh(input: RefreshInput<'_>) -> RefreshPlan {
    let mut planner = Planner::new(input);
    planner.run();
    planner.plan
}

/// The baseline import object a diagram entity corresponds to.
#[derive(Copy, Clone)]
enum BaselineObject<'a> {
    Table(&'a ImportedTable),
    View(&'a ImportedView),
    CustomType(&'a ImportedCustomType),
    Placeholder(&'a ImportedPlaceholder),
}

/// A shared constraint tag for matching diagram constraints against
/// imported ones (the model's kind carries IDs; the DTO's does not).
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum ConstraintTag {
    PrimaryKey,
    ForeignKey,
    Unique,
    Check,
}

fn dto_constraint_tag(kind: crate::dto::ImportedConstraintKind) -> ConstraintTag {
    match kind {
        crate::dto::ImportedConstraintKind::PrimaryKey => ConstraintTag::PrimaryKey,
        crate::dto::ImportedConstraintKind::ForeignKey => ConstraintTag::ForeignKey,
        crate::dto::ImportedConstraintKind::Unique => ConstraintTag::Unique,
        crate::dto::ImportedConstraintKind::Check => ConstraintTag::Check,
    }
}

fn diagram_constraint_tag(kind: &sqlly_diagram_model::ConstraintKind) -> ConstraintTag {
    match kind {
        sqlly_diagram_model::ConstraintKind::PrimaryKey => ConstraintTag::PrimaryKey,
        sqlly_diagram_model::ConstraintKind::ForeignKey { .. } => ConstraintTag::ForeignKey,
        sqlly_diagram_model::ConstraintKind::Unique => ConstraintTag::Unique,
        sqlly_diagram_model::ConstraintKind::Check => ConstraintTag::Check,
    }
}

/// Precomputed per-entity lookup tables built once per `plan_refresh` call so
/// per-entity `local_edits` never scans the full diagram's relationships or notes.
struct DiagramIndexes {
    user_rel_entities: HashSet<EntityId>,
    entity_note_counts: HashMap<EntityId, usize>,
    column_notes_by_entity: HashMap<EntityId, Vec<ColumnId>>,
}

impl DiagramIndexes {
    fn build(diagram: &Diagram) -> Self {
        let mut user_rel_entities = HashSet::new();
        for relationship in diagram.relationships.values() {
            if matches!(
                relationship.provenance,
                Provenance::UserCreated | Provenance::Inferred
            ) {
                user_rel_entities.insert(relationship.source_entity);
                user_rel_entities.insert(relationship.target_entity);
            }
        }
        let mut entity_note_counts = HashMap::new();
        let mut column_notes_by_entity: HashMap<EntityId, Vec<ColumnId>> = HashMap::new();
        for note in diagram.notes.values() {
            match note.anchor {
                Some(NoteAnchor::Entity(eid)) => {
                    *entity_note_counts.entry(eid).or_insert(0) += 1;
                }
                Some(NoteAnchor::Column(eid, cid)) => {
                    column_notes_by_entity.entry(eid).or_default().push(cid);
                }
                None => {}
            }
        }
        Self {
            user_rel_entities,
            entity_note_counts,
            column_notes_by_entity,
        }
    }
}

/// Lazily constructed reverse-adjacency index so multiple single-entity or
/// single-column cascade previews run in O(degree) while remaining
/// bit-identical to `sqlly_diagram_model::preview_cascade`.
struct CascadeIndex {
    /// Target entity -> `(owner_entity, constraint_id)` in ascending `(EntityId, ConstraintId)` order.
    referencing_fks: HashMap<EntityId, Vec<(EntityId, ConstraintId)>>,
    /// Entity -> incident relationships in ascending `RelationshipId` order.
    rels_by_entity: HashMap<EntityId, Vec<RelationshipId>>,
    /// Entity -> areas mentioning it in ascending `AreaId` order.
    areas_by_entity: HashMap<EntityId, Vec<AreaId>>,
    /// Entity -> notes anchored to the entity or any of its columns in ascending `NoteId` order.
    notes_by_entity: HashMap<EntityId, Vec<NoteId>>,
}

impl CascadeIndex {
    fn build(diagram: &Diagram) -> Self {
        let mut referencing_fks: HashMap<EntityId, Vec<(EntityId, ConstraintId)>> = HashMap::new();
        for (&owner_id, entity) in &diagram.entities {
            for (&cid, constraint) in &entity.constraints {
                if let sqlly_diagram_model::ConstraintKind::ForeignKey { ref_entity, .. } =
                    constraint.kind
                {
                    referencing_fks
                        .entry(ref_entity)
                        .or_default()
                        .push((owner_id, cid));
                }
            }
        }

        let mut rels_by_entity: HashMap<EntityId, Vec<RelationshipId>> = HashMap::new();
        for (&rid, rel) in &diagram.relationships {
            rels_by_entity
                .entry(rel.source_entity)
                .or_default()
                .push(rid);
            if rel.target_entity != rel.source_entity {
                rels_by_entity
                    .entry(rel.target_entity)
                    .or_default()
                    .push(rid);
            }
        }

        let mut areas_by_entity: HashMap<EntityId, Vec<AreaId>> = HashMap::new();
        for (&aid, area) in &diagram.areas {
            for &eid in &area.members {
                let entry = areas_by_entity.entry(eid).or_default();
                if entry.last() != Some(&aid) {
                    entry.push(aid);
                }
            }
        }

        let mut notes_by_entity: HashMap<EntityId, Vec<NoteId>> = HashMap::new();
        for (&nid, note) in &diagram.notes {
            match note.anchor {
                Some(NoteAnchor::Entity(eid) | NoteAnchor::Column(eid, _)) => {
                    notes_by_entity.entry(eid).or_default().push(nid);
                }
                None => {}
            }
        }

        Self {
            referencing_fks,
            rels_by_entity,
            areas_by_entity,
            notes_by_entity,
        }
    }

    fn preview_entity(&self, diagram: &Diagram, entity_id: EntityId) -> CascadePreview {
        let Some(entity) = diagram.entities.get(&entity_id) else {
            return CascadePreview::default();
        };
        let mut preview = CascadePreview::default();
        preview.entities.insert(entity_id, entity.columns.clone());
        preview
            .constraints
            .insert(entity_id, entity.constraints.keys().copied().collect());
        preview
            .indexes
            .insert(entity_id, entity.indexes.keys().copied().collect());

        if let Some(fks) = self.referencing_fks.get(&entity_id) {
            for &(owner_id, cid) in fks {
                if owner_id != entity_id {
                    preview.constraints.entry(owner_id).or_default().push(cid);
                }
            }
        }

        if let Some(rels) = self.rels_by_entity.get(&entity_id) {
            preview.relationships = rels.clone();
        }
        if let Some(notes) = self.notes_by_entity.get(&entity_id) {
            preview.notes = notes.clone();
        }

        if let Some(candidate_areas) = self.areas_by_entity.get(&entity_id) {
            let mut removed_areas: BTreeSet<AreaId> = BTreeSet::new();
            for &aid in candidate_areas {
                if let Some(area) = diagram.areas.get(&aid)
                    && !area.members.is_empty()
                    && area.members.iter().all(|m| *m == entity_id)
                {
                    preview.areas.push(aid);
                    removed_areas.insert(aid);
                }
            }
            if !removed_areas.is_empty() {
                for (&area_id, area) in &diagram.areas {
                    if removed_areas.contains(&area_id) {
                        continue;
                    }
                    if area
                        .parent
                        .is_some_and(|parent_id| removed_areas.contains(&parent_id))
                    {
                        let mut visited = BTreeSet::new();
                        visited.insert(area_id);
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
                        preview.reparented_areas.insert(area_id, candidate);
                    }
                }
            }
        }

        preview
    }

    fn preview_column(
        &self,
        diagram: &Diagram,
        entity_id: EntityId,
        column_id: ColumnId,
    ) -> CascadePreview {
        let Some(entity) = diagram.entities.get(&entity_id) else {
            return CascadePreview::default();
        };
        if !entity.column_data.contains_key(&column_id) {
            return CascadePreview::default();
        }
        let mut preview = CascadePreview::default();

        // Orphaned FKs on any entity referencing `(entity_id, column_id)`.
        if let Some(fks) = self.referencing_fks.get(&entity_id) {
            for &(owner_id, cid) in fks {
                if let Some(owner) = diagram.entities.get(&owner_id)
                    && let Some(constraint) = owner.constraints.get(&cid)
                    && matches!(
                        &constraint.kind,
                        sqlly_diagram_model::ConstraintKind::ForeignKey { ref_columns, .. }
                            if ref_columns.contains(&column_id)
                    )
                {
                    preview.constraints.entry(owner_id).or_default().push(cid);
                }
            }
        }

        // Column on the surviving entity plus local constraints and indexes.
        let removed: Vec<ColumnId> = entity
            .columns
            .iter()
            .filter(|c| **c == column_id)
            .copied()
            .collect();
        if !removed.is_empty() {
            preview.columns.insert(entity_id, removed);
            let dropped_constraints: Vec<ConstraintId> = entity
                .constraints
                .iter()
                .filter(|(_, constraint)| constraint.columns.contains(&column_id))
                .map(|(id, _)| *id)
                .collect();
            if !dropped_constraints.is_empty() {
                if let Some(existing) = preview.constraints.remove(&entity_id) {
                    let merged: BTreeSet<ConstraintId> =
                        existing.into_iter().chain(dropped_constraints).collect();
                    preview
                        .constraints
                        .insert(entity_id, merged.into_iter().collect());
                } else {
                    preview.constraints.insert(entity_id, dropped_constraints);
                }
            }
            let dropped_indexes: Vec<IndexId> = entity
                .indexes
                .iter()
                .filter(|(_, index)| {
                    index.keys.iter().any(|k| k.column == Some(column_id))
                        || index.includes.contains(&column_id)
                })
                .map(|(id, _)| *id)
                .collect();
            if !dropped_indexes.is_empty() {
                preview.indexes.insert(entity_id, dropped_indexes);
            }
        }

        if let Some(rels) = self.rels_by_entity.get(&entity_id) {
            for &rid in rels {
                if let Some(rel) = diagram.relationships.get(&rid)
                    && rel.column_pairs.iter().any(|(source, target)| {
                        (rel.source_entity == entity_id && *source == column_id)
                            || (rel.target_entity == entity_id && *target == column_id)
                    })
                {
                    preview.relationships.push(rid);
                }
            }
        }

        if let Some(notes) = self.notes_by_entity.get(&entity_id) {
            for &nid in notes {
                if let Some(note) = diagram.notes.get(&nid)
                    && matches!(note.anchor, Some(NoteAnchor::Column(eid, cid)) if eid == entity_id && cid == column_id)
                {
                    preview.notes.push(nid);
                }
            }
        }

        preview
    }
}

struct Planner<'a> {
    source: SourceId,
    dialect: Dialect,
    baseline: &'a ImportResult,
    current: &'a ImportResult,
    diagram: &'a Diagram,
    policy: RefreshPolicy,
    renames: Vec<RenameMapping>,
    plan: RefreshPlan,
    diag_idx: DiagramIndexes,
    cascade_idx: OnceCell<CascadeIndex>,
}

impl<'a> Planner<'a> {
    fn new(input: RefreshInput<'a>) -> Self {
        let plan = RefreshPlan {
            source: input.source,
            baseline_fingerprint: input.baseline.snapshot_fingerprint,
            current_fingerprint: input.current.snapshot_fingerprint,
            unchanged: 0,
            local_only: 0,
            additions: Vec::new(),
            removals: Vec::new(),
            updates: Vec::new(),
            moves: Vec::new(),
            renames: Vec::new(),
            conflicts: Vec::new(),
            diagnostics: ImportDiagnostics::default(),
        };
        let diag_idx = DiagramIndexes::build(input.diagram);
        Self {
            source: input.source,
            dialect: input.dialect,
            baseline: input.baseline,
            current: input.current,
            diagram: input.diagram,
            policy: input.policy,
            renames: input.renames,
            plan,
            diag_idx,
            cascade_idx: OnceCell::new(),
        }
    }

    fn cascade_index(&self) -> &CascadeIndex {
        self.cascade_idx
            .get_or_init(|| CascadeIndex::build(self.diagram))
    }

    fn fold(&self, name: &str) -> String {
        self.dialect.identifier_policy().fold(name)
    }

    fn fold_qualified(&self, qualified: &str) -> String {
        self.fold(qualified)
    }

    fn run(&mut self) {
        if !self.check_source_agreement() {
            return;
        }

        // Index baseline and current by folded qualified name, per kind.
        let mut baseline_tables: BTreeMap<String, &ImportedTable> = BTreeMap::new();
        let mut baseline_views: BTreeMap<String, &ImportedView> = BTreeMap::new();
        let mut baseline_types: BTreeMap<String, &ImportedCustomType> = BTreeMap::new();
        let mut baseline_placeholders: BTreeMap<String, &ImportedPlaceholder> = BTreeMap::new();
        for table in &self.baseline.tables {
            baseline_tables.insert(self.fold_qualified(&table.provenance.qualified_name), table);
        }
        for view in &self.baseline.views {
            baseline_views.insert(self.fold_qualified(&view.provenance.qualified_name), view);
        }
        for custom_type in &self.baseline.custom_types {
            baseline_types.insert(
                self.fold_qualified(&custom_type.provenance.qualified_name),
                custom_type,
            );
        }
        for placeholder in &self.baseline.placeholders {
            baseline_placeholders.insert(
                self.fold_qualified(&placeholder.provenance.qualified_name),
                placeholder,
            );
        }

        let mut current_tables: BTreeMap<String, &ImportedTable> = BTreeMap::new();
        let mut current_views: BTreeMap<String, &ImportedView> = BTreeMap::new();
        let mut current_types: BTreeMap<String, &ImportedCustomType> = BTreeMap::new();
        let mut current_placeholders: BTreeMap<String, &ImportedPlaceholder> = BTreeMap::new();
        for table in &self.current.tables {
            current_tables.insert(self.fold_qualified(&table.provenance.qualified_name), table);
        }
        for view in &self.current.views {
            current_views.insert(self.fold_qualified(&view.provenance.qualified_name), view);
        }
        for custom_type in &self.current.custom_types {
            current_types.insert(
                self.fold_qualified(&custom_type.provenance.qualified_name),
                custom_type,
            );
        }
        for placeholder in &self.current.placeholders {
            current_placeholders.insert(
                self.fold_qualified(&placeholder.provenance.qualified_name),
                placeholder,
            );
        }

        // Diagram entities imported from this source, keyed by their
        // baseline qualified name (source_identity); every diagram entity
        // by bare folded name for collision checks; placeholder entities
        // as a set; and the diagram's custom types by bare folded name
        // (the model carries no source identity on types, so they match
        // by name).
        let mut imported_entities: BTreeMap<String, EntityId> = BTreeMap::new();
        let mut all_entities: BTreeMap<String, EntityId> = BTreeMap::new();
        let mut placeholder_entities: BTreeSet<EntityId> = BTreeSet::new();
        for (entity_id, entity) in &self.diagram.entities {
            all_entities.insert(self.fold(&entity.name), *entity_id);
            let Some(identity) = &entity.source_identity else {
                continue;
            };
            if identity.source != self.source {
                continue;
            }
            let folded = self.fold_qualified(&identity.qualified_name);
            imported_entities.insert(folded.clone(), *entity_id);
            if entity.kind == sqlly_diagram_model::EntityKind::ExternalPlaceholder {
                placeholder_entities.insert(*entity_id);
            }
        }
        let type_names: BTreeMap<String, TypeId> = self
            .diagram
            .custom_types
            .values()
            .map(|custom_type| (self.fold(&custom_type.name), custom_type.id))
            .collect();

        self.apply_renames(
            &mut baseline_tables,
            &mut baseline_views,
            &mut baseline_types,
            &mut baseline_placeholders,
            &mut current_tables,
            &mut current_views,
            &mut current_types,
            &mut current_placeholders,
            &mut imported_entities,
        );

        self.plan_additions(
            &baseline_tables,
            &baseline_views,
            &baseline_types,
            &baseline_placeholders,
            &current_tables,
            &current_views,
            &current_types,
            &current_placeholders,
            &imported_entities,
            &all_entities,
            &placeholder_entities,
            &type_names,
        );

        self.plan_deletions(
            &baseline_tables,
            &baseline_views,
            &baseline_types,
            &baseline_placeholders,
            &current_tables,
            &current_views,
            &current_types,
            &current_placeholders,
            &imported_entities,
            &type_names,
        );

        self.plan_survivors(
            &baseline_tables,
            &baseline_views,
            &baseline_types,
            &baseline_placeholders,
            &current_tables,
            &current_views,
            &current_types,
            &current_placeholders,
            &imported_entities,
        );

        self.normalize();
    }

    /// A refresh compares two results from the same catalog; a mismatch is
    /// a caller error and produces an empty plan plus an error diagnostic.
    fn check_source_agreement(&mut self) -> bool {
        let same_catalog = self.baseline.source.dialect == self.current.source.dialect
            && self.baseline.source.catalog == self.current.source.catalog;
        if !same_catalog {
            self.plan.diagnostics.push(
                ImportDiagnostic::new(
                    DiagnosticSeverity::Error,
                    "refresh-source-mismatch",
                    "baseline and current results come from different catalogs",
                )
                .about(self.baseline.source.catalog.clone()),
            );
        }
        same_catalog
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_renames(
        &mut self,
        baseline_tables: &mut BTreeMap<String, &'a ImportedTable>,
        baseline_views: &mut BTreeMap<String, &'a ImportedView>,
        baseline_types: &mut BTreeMap<String, &'a ImportedCustomType>,
        baseline_placeholders: &mut BTreeMap<String, &'a ImportedPlaceholder>,
        current_tables: &mut BTreeMap<String, &'a ImportedTable>,
        current_views: &mut BTreeMap<String, &'a ImportedView>,
        current_types: &mut BTreeMap<String, &'a ImportedCustomType>,
        current_placeholders: &mut BTreeMap<String, &'a ImportedPlaceholder>,
        imported_entities: &mut BTreeMap<String, EntityId>,
    ) {
        for mapping in &self.renames {
            let from = self.fold_qualified(&mapping.from);
            let to = self.fold_qualified(&mapping.to);
            let baseline_exists = baseline_tables.contains_key(&from)
                || baseline_views.contains_key(&from)
                || baseline_types.contains_key(&from)
                || baseline_placeholders.contains_key(&from);
            let current_exists = current_tables.contains_key(&to)
                || current_views.contains_key(&to)
                || current_types.contains_key(&to)
                || current_placeholders.contains_key(&to);
            let entity = imported_entities.get(&from).copied();
            if !(baseline_exists && current_exists) {
                self.plan.diagnostics.push(
                    ImportDiagnostic::new(
                        DiagnosticSeverity::Warning,
                        "refresh-mapping-unused",
                        "rename mapping did not match both a baseline and a current object",
                    )
                    .about(mapping.from.clone()),
                );
                continue;
            }
            let Some(entity) = entity else {
                self.plan.diagnostics.push(
                    ImportDiagnostic::new(
                        DiagnosticSeverity::Warning,
                        "refresh-mapping-unused",
                        "rename mapping matched both sides but no imported entity carries the baseline name",
                    )
                    .about(mapping.from.clone()),
                );
                continue;
            };
            // The current side already lives under the new name and stays
            // in its maps. Rekey the baseline object and the entity index
            // under the NEW folded name (removing the old key), so the
            // diff pass still compares their content (this is how a
            // mapped schema move ends up as a `Move`, not as
            // add + remove).
            rekey(baseline_tables, &from, &to);
            rekey(baseline_views, &from, &to);
            rekey(baseline_types, &from, &to);
            rekey(baseline_placeholders, &from, &to);
            rekey(imported_entities, &from, &to);
            let new_name = current_tables
                .get(&to)
                .map(|object| object.provenance.qualified_name.clone())
                .or_else(|| {
                    current_views
                        .get(&to)
                        .map(|object| object.provenance.qualified_name.clone())
                })
                .or_else(|| {
                    current_types
                        .get(&to)
                        .map(|object| object.provenance.qualified_name.clone())
                })
                .or_else(|| {
                    current_placeholders
                        .get(&to)
                        .map(|object| object.provenance.qualified_name.clone())
                })
                .unwrap_or_else(|| mapping.to.clone());
            self.plan.renames.push(Rename {
                old_qualified_name: mapping.from.clone(),
                new_qualified_name: new_name,
                entity,
            });
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_additions(
        &mut self,
        baseline_tables: &BTreeMap<String, &'a ImportedTable>,
        baseline_views: &BTreeMap<String, &'a ImportedView>,
        baseline_types: &BTreeMap<String, &'a ImportedCustomType>,
        baseline_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
        current_tables: &BTreeMap<String, &'a ImportedTable>,
        current_views: &BTreeMap<String, &'a ImportedView>,
        current_types: &BTreeMap<String, &'a ImportedCustomType>,
        current_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
        imported_entities: &BTreeMap<String, EntityId>,
        all_entities: &BTreeMap<String, EntityId>,
        placeholder_entities: &BTreeSet<EntityId>,
        type_names: &BTreeMap<String, TypeId>,
    ) {
        let mut additions: Vec<Addition> = Vec::new();
        let mut conflicts: Vec<Conflict> = Vec::new();

        for (folded, table) in current_tables {
            // A baseline *placeholder* under this name is the fill case:
            // the real table arrived, and the addition converts the
            // placeholder in place. Only a baseline *table* means it
            // already existed.
            if baseline_tables.contains_key(folded) {
                continue;
            }
            self.consider_addition(
                folded,
                AddedKind::Table,
                &table.provenance.qualified_name,
                imported_entities,
                all_entities,
                placeholder_entities,
                type_names,
                &mut additions,
                &mut conflicts,
            );
        }
        for (folded, view) in current_views {
            if baseline_views.contains_key(folded) {
                continue;
            }
            let kind = if view.materialized {
                AddedKind::MaterializedView
            } else {
                AddedKind::View
            };
            self.consider_addition(
                folded,
                kind,
                &view.provenance.qualified_name,
                imported_entities,
                all_entities,
                placeholder_entities,
                type_names,
                &mut additions,
                &mut conflicts,
            );
        }
        for (folded, custom_type) in current_types {
            if baseline_types.contains_key(folded) {
                continue;
            }
            self.consider_addition(
                folded,
                AddedKind::CustomType,
                &custom_type.provenance.qualified_name,
                imported_entities,
                all_entities,
                placeholder_entities,
                type_names,
                &mut additions,
                &mut conflicts,
            );
        }
        for (folded, placeholder) in current_placeholders {
            if baseline_placeholders.contains_key(folded) {
                continue;
            }
            self.consider_addition(
                folded,
                AddedKind::Placeholder,
                &placeholder.provenance.qualified_name,
                imported_entities,
                all_entities,
                placeholder_entities,
                type_names,
                &mut additions,
                &mut conflicts,
            );
        }

        additions.sort_by(|a, b| a.qualified_name.cmp(&b.qualified_name));
        conflicts.sort_by(conflict_key);
        self.plan.additions = additions;
        self.plan.conflicts.extend(conflicts);
    }

    /// Decides what one not-in-baseline current object becomes: a plain
    /// addition, an in-place placeholder fill, or a name collision.
    #[allow(clippy::too_many_arguments)]
    fn consider_addition(
        &self,
        folded_qualified: &str,
        kind: AddedKind,
        qualified: &str,
        imported_entities: &BTreeMap<String, EntityId>,
        all_entities: &BTreeMap<String, EntityId>,
        placeholder_entities: &BTreeSet<EntityId>,
        type_names: &BTreeMap<String, TypeId>,
        additions: &mut Vec<Addition>,
        conflicts: &mut Vec<Conflict>,
    ) {
        // Bare folded name — diagram entity names and type names are
        // schema-less, so collision checks compare bare names while
        // imported-entity identity compares qualified names.
        let bare_name = self.fold(qualified.rsplit('.').next().unwrap_or(qualified));

        // Custom types: the diagram's type records match by bare name; a
        // same-named type means a duplicate record — conflict only, no
        // addition planned (the caller resolves the duplicate).
        if kind == AddedKind::CustomType {
            if let Some(_type_id) = type_names.get(&bare_name).copied() {
                conflicts.push(Conflict {
                    qualified_name: qualified.to_owned(),
                    entity: None,
                    kind: ConflictKind::NameCollision,
                    resolution: ConflictResolution::Pending,
                    detail: format!(
                        "the diagram already has a type named {bare_name}; a source object of the same name appeared"
                    ),
                });
                return;
            }
            additions.push(Addition {
                qualified_name: qualified.to_owned(),
                kind,
                fills_placeholder: None,
            });
            return;
        }

        // Entities: first check whether a local imported entity already
        // claims this qualified name.
        match imported_entities.get(folded_qualified).copied() {
            Some(entity_id) if placeholder_entities.contains(&entity_id) => {
                // The placeholder becomes the real object in place.
                additions.push(Addition {
                    qualified_name: qualified.to_owned(),
                    kind,
                    fills_placeholder: Some(entity_id),
                });
            }
            Some(entity_id) => {
                // The diagram holds an imported entity under this name
                // that the baseline does not know — the caller must
                // reconcile before refreshing (a stale baseline).
                conflicts.push(Conflict {
                    qualified_name: qualified.to_owned(),
                    entity: Some(entity_id),
                    kind: ConflictKind::NameCollision,
                    resolution: ConflictResolution::Pending,
                    detail: "the diagram already has an imported entity under this name that the baseline does not know".to_owned(),
                });
            }
            None => {
                if let Some(entity_id) = all_entities.get(&bare_name).copied() {
                    // A diagram entity (user-created or from another
                    // source) uses this name; whether the schemas truly
                    // collide is resolved at commit. Design-only objects
                    // are never removed by a refresh (Spec §8), so the
                    // addition is planned and the collision surfaced.
                    conflicts.push(Conflict {
                        qualified_name: qualified.to_owned(),
                        entity: Some(entity_id),
                        kind: ConflictKind::NameCollision,
                        resolution: ConflictResolution::Pending,
                        detail:
                            "a source object appeared under a name a diagram entity already uses"
                                .to_owned(),
                    });
                }
                additions.push(Addition {
                    qualified_name: qualified.to_owned(),
                    kind,
                    fills_placeholder: None,
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_deletions(
        &mut self,
        baseline_tables: &BTreeMap<String, &'a ImportedTable>,
        baseline_views: &BTreeMap<String, &'a ImportedView>,
        baseline_types: &BTreeMap<String, &'a ImportedCustomType>,
        baseline_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
        current_tables: &BTreeMap<String, &'a ImportedTable>,
        current_views: &BTreeMap<String, &'a ImportedView>,
        current_types: &BTreeMap<String, &'a ImportedCustomType>,
        current_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
        imported_entities: &BTreeMap<String, EntityId>,
        type_names: &BTreeMap<String, TypeId>,
    ) {
        let mut removals: Vec<Removal> = Vec::new();
        let mut conflicts: Vec<Conflict> = Vec::new();

        // Whole objects gone from the source. Baseline placeholders that
        // the current result covers as real tables/views are being
        // *filled in place* (see `Addition::fills_placeholder`), not
        // deleted — skipping them here keeps the plan from deleting the
        // entity the addition would convert.
        let gone: Vec<(&String, String)> = baseline_tables
            .iter()
            .filter(|(name, _)| !current_tables.contains_key(*name))
            .map(|(name, table)| (name, table.provenance.qualified_name.clone()))
            .chain(
                baseline_views
                    .iter()
                    .filter(|(name, _)| !current_views.contains_key(*name))
                    .map(|(name, view)| (name, view.provenance.qualified_name.clone())),
            )
            .chain(
                baseline_types
                    .iter()
                    .filter(|(name, _)| !current_types.contains_key(*name))
                    .map(|(name, custom_type)| {
                        (name, custom_type.provenance.qualified_name.clone())
                    }),
            )
            .chain(
                baseline_placeholders
                    .iter()
                    .filter(|(name, _)| {
                        !current_placeholders.contains_key(*name)
                            && !current_tables.contains_key(*name)
                            && !current_views.contains_key(*name)
                    })
                    .map(|(name, placeholder)| {
                        (name, placeholder.provenance.qualified_name.clone())
                    }),
            )
            .collect();

        for (folded, qualified) in gone {
            let Some(entity_id) = imported_entities.get(folded).copied() else {
                // Not an imported entity. Custom types match by name; any
                // other object the diagram does not have is convergence.
                if let Some(type_id) = type_names
                    .get(&self.fold(qualified.rsplit('.').next().unwrap_or(&qualified)))
                    .copied()
                {
                    removals.push(Removal {
                        target: RemovalTarget::CustomType { type_id },
                        qualified_name: qualified.clone(),
                        cascade: CascadePreview::default(),
                        kept_local: false,
                    });
                } else {
                    self.plan.diagnostics.push(
                        ImportDiagnostic::new(
                            DiagnosticSeverity::Info,
                            "refresh-local-missing",
                            "source deleted an object the diagram no longer has",
                        )
                        .about(qualified.clone()),
                    );
                }
                continue;
            };
            let entity = &self.diagram.entities[&entity_id];
            let baseline = self.baseline_object(
                folded,
                baseline_tables,
                baseline_views,
                baseline_types,
                baseline_placeholders,
            );
            let any_edit =
                has_any_local_edit(entity, baseline, self.diagram, self.dialect, &self.diag_idx);
            if !any_edit {
                removals.push(self.entity_removal(entity_id, qualified.clone(), false));
                continue;
            }
            match self.policy.edits {
                EditPolicy::TakeSource => {
                    removals.push(self.entity_removal(entity_id, qualified.clone(), false));
                }
                EditPolicy::KeepLocalEdits => {
                    // Kept as design-only: user-added columns and local
                    // edits survive; the entry (with its cascade preview)
                    // is information the UI can surface.
                    removals.push(self.entity_removal(entity_id, qualified.clone(), true));
                }
                EditPolicy::Ask => {
                    conflicts.push(Conflict {
                        qualified_name: qualified.clone(),
                        entity: Some(entity_id),
                        kind: ConflictKind::SourceDeleted,
                        resolution: ConflictResolution::Pending,
                        detail: format!(
                            "the source deleted {qualified} but the diagram has local edits on it"
                        ),
                    });
                }
            }
        }

        removals.sort_by(removal_key);
        conflicts.sort_by(conflict_key);
        self.plan.removals.extend(removals);
        self.plan.conflicts.extend(conflicts);
    }

    fn entity_removal(&self, entity_id: EntityId, qualified: String, kept_local: bool) -> Removal {
        let cascade = self.cascade_index().preview_entity(self.diagram, entity_id);
        Removal {
            target: RemovalTarget::Entity { entity: entity_id },
            qualified_name: qualified,
            cascade,
            kept_local,
        }
    }

    fn column_removal(
        &self,
        entity_id: EntityId,
        column_id: ColumnId,
        name: &str,
        qualified: &str,
        kept_local: bool,
    ) -> Removal {
        let cascade = self
            .cascade_index()
            .preview_column(self.diagram, entity_id, column_id);
        Removal {
            target: RemovalTarget::Column {
                entity: entity_id,
                column: column_id,
                name: name.to_owned(),
            },
            qualified_name: qualified.to_owned(),
            cascade,
            kept_local,
        }
    }

    fn baseline_object(
        &'a self,
        folded: &str,
        baseline_tables: &BTreeMap<String, &'a ImportedTable>,
        baseline_views: &BTreeMap<String, &'a ImportedView>,
        baseline_types: &BTreeMap<String, &'a ImportedCustomType>,
        baseline_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
    ) -> BaselineObject<'a> {
        if let Some(table) = baseline_tables.get(folded) {
            return BaselineObject::Table(table);
        }
        if let Some(view) = baseline_views.get(folded) {
            return BaselineObject::View(view);
        }
        if let Some(custom_type) = baseline_types.get(folded) {
            return BaselineObject::CustomType(custom_type);
        }
        if let Some(placeholder) = baseline_placeholders.get(folded) {
            return BaselineObject::Placeholder(placeholder);
        }
        unreachable!("baseline_object called with a name absent from every baseline index");
    }

    #[allow(clippy::too_many_arguments)]
    fn plan_survivors(
        &mut self,
        baseline_tables: &BTreeMap<String, &'a ImportedTable>,
        baseline_views: &BTreeMap<String, &'a ImportedView>,
        baseline_types: &BTreeMap<String, &'a ImportedCustomType>,
        baseline_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
        current_tables: &BTreeMap<String, &'a ImportedTable>,
        current_views: &BTreeMap<String, &'a ImportedView>,
        current_types: &BTreeMap<String, &'a ImportedCustomType>,
        current_placeholders: &BTreeMap<String, &'a ImportedPlaceholder>,
        imported_entities: &BTreeMap<String, EntityId>,
    ) {
        let mut updates: Vec<Update> = Vec::new();
        let mut moves: Vec<Move> = Vec::new();
        let mut removals: Vec<Removal> = Vec::new();
        let mut conflicts: Vec<Conflict> = Vec::new();
        let mut unchanged = 0usize;
        let mut local_only = 0usize;

        // Tables: the deep diff (columns, constraints, indexes, ordinals).
        for (folded, current_table) in current_tables {
            let Some(baseline_table) = baseline_tables.get(folded) else {
                continue; // addition, handled above
            };
            let Some(entity_id) = imported_entities.get(folded).copied() else {
                continue;
            };
            let entity = &self.diagram.entities[&entity_id];
            if tables_source_equal(baseline_table, current_table) {
                if has_any_local_edit(
                    entity,
                    BaselineObject::Table(baseline_table),
                    self.diagram,
                    self.dialect,
                    &self.diag_idx,
                ) {
                    local_only += 1;
                } else {
                    unchanged += 1;
                }
                continue;
            }
            let source_diff = TableDiff::compute(baseline_table, current_table, self.dialect);
            if !source_diff.any() {
                if has_any_local_edit(
                    entity,
                    BaselineObject::Table(baseline_table),
                    self.diagram,
                    self.dialect,
                    &self.diag_idx,
                ) {
                    local_only += 1;
                } else {
                    unchanged += 1;
                }
                continue;
            }
            let edits = local_edits(
                entity,
                BaselineObject::Table(baseline_table),
                self.diagram,
                self.dialect,
                &self.diag_idx,
            );
            let qualified = current_table.provenance.qualified_name.clone();
            emit_table_changes(
                self,
                entity_id,
                &qualified,
                entity,
                &source_diff,
                &edits,
                &mut updates,
                &mut moves,
                &mut removals,
                &mut conflicts,
            );
        }

        // Views: definition, dependencies, columns, comment.
        for (folded, current_view) in current_views {
            let Some(baseline_view) = baseline_views.get(folded) else {
                continue;
            };
            let Some(entity_id) = imported_entities.get(folded).copied() else {
                continue;
            };
            let entity = &self.diagram.entities[&entity_id];
            if views_source_equal(baseline_view, current_view) {
                if has_any_local_edit(
                    entity,
                    BaselineObject::View(baseline_view),
                    self.diagram,
                    self.dialect,
                    &self.diag_idx,
                ) {
                    local_only += 1;
                } else {
                    unchanged += 1;
                }
                continue;
            }
            let source_diff = ViewDiff::compute(baseline_view, current_view);
            let edits = local_edits(
                entity,
                BaselineObject::View(baseline_view),
                self.diagram,
                self.dialect,
                &self.diag_idx,
            );
            let qualified = current_view.provenance.qualified_name.clone();
            emit_flat_changes(
                self,
                entity_id,
                &qualified,
                source_diff.updates(),
                &edits,
                &mut updates,
                &mut conflicts,
            );
        }

        // Custom types: definition and dependency list. The model's
        // custom types carry no source identity, so updates are matched
        // by name and local edits cannot be detected — source diffs apply
        // directly.
        for (folded, current_type) in current_types {
            let Some(baseline_type) = baseline_types.get(folded) else {
                continue;
            };
            if types_source_equal(baseline_type, current_type) {
                unchanged += 1;
                continue;
            }
            let source_diff = TypeDiff::compute(baseline_type, current_type);
            let qualified = current_type.provenance.qualified_name.clone();
            for (field, from, to) in source_diff.updates() {
                updates.push(Update {
                    target: UpdateTarget::CustomType(qualified.clone()),
                    qualified_name: qualified.clone(),
                    column: None,
                    field,
                    from,
                    to,
                });
            }
        }

        // Placeholders: referenced_by drift.
        for (folded, current_placeholder) in current_placeholders {
            let Some(baseline_placeholder) = baseline_placeholders.get(folded) else {
                continue;
            };
            let Some(entity_id) = imported_entities.get(folded).copied() else {
                continue;
            };
            if baseline_placeholder.referenced_by == current_placeholder.referenced_by {
                unchanged += 1;
                continue;
            }
            updates.push(Update {
                target: UpdateTarget::Entity(entity_id),
                qualified_name: current_placeholder.provenance.qualified_name.clone(),
                column: None,
                field: UpdateField::PlaceholderReferencedBy,
                from: Some(join_list(&baseline_placeholder.referenced_by)),
                to: Some(join_list(&current_placeholder.referenced_by)),
            });
        }

        updates.sort_by(|a, b| {
            (&a.qualified_name, &a.column, &a.field, &a.from, &a.to).cmp(&(
                &b.qualified_name,
                &b.column,
                &b.field,
                &b.from,
                &b.to,
            ))
        });
        moves.sort_by(|a, b| (&a.qualified_name, &a.kind).cmp(&(&b.qualified_name, &b.kind)));
        removals.sort_by(removal_key);
        conflicts.sort_by(conflict_key);

        self.plan.updates.extend(updates);
        self.plan.moves.extend(moves);
        self.plan.removals.extend(removals);
        self.plan.conflicts.extend(conflicts);
        self.plan.unchanged = unchanged;
        self.plan.local_only = local_only;
    }

    fn normalize(&mut self) {
        self.plan.diagnostics.normalize();
    }
}

/// Rekeys `map`: moves the entry at `from` to `to` when present.
fn rekey<T>(map: &mut BTreeMap<String, T>, from: &str, to: &str) {
    if let Some(value) = map.remove(from) {
        map.insert(to.to_owned(), value);
    }
}

/// Sort key for conflicts.
fn conflict_key(a: &Conflict, b: &Conflict) -> std::cmp::Ordering {
    (&a.qualified_name, &a.kind).cmp(&(&b.qualified_name, &b.kind))
}

/// Sort key for removals: entity removals before column removals of the
/// same entity, both alphabetical.
fn removal_key(a: &Removal, b: &Removal) -> std::cmp::Ordering {
    fn key(removal: &Removal) -> (&str, &str) {
        match &removal.target {
            RemovalTarget::Entity { .. } => (removal.qualified_name.as_str(), ""),
            RemovalTarget::Column { name, .. } => (removal.qualified_name.as_str(), name.as_str()),
            RemovalTarget::CustomType { .. } => (removal.qualified_name.as_str(), "\u{0}type"),
        }
    }
    key(a).cmp(&key(b))
}

/// Exact zero-allocation equality check over every field `TableDiff::compute`
/// inspects (immune to test fixtures with dummy provenance fingerprints).
fn tables_source_equal(a: &ImportedTable, b: &ImportedTable) -> bool {
    a.schema == b.schema
        && a.comment == b.comment
        && a.columns == b.columns
        && a.constraints == b.constraints
        && a.indexes == b.indexes
}

/// Exact zero-allocation equality check over every field `ViewDiff::compute`
/// inspects.
fn views_source_equal(a: &ImportedView, b: &ImportedView) -> bool {
    a.definition == b.definition && a.dependencies == b.dependencies && a.comment == b.comment
}

/// Exact zero-allocation equality check over every field `TypeDiff::compute`
/// inspects.
fn types_source_equal(a: &ImportedCustomType, b: &ImportedCustomType) -> bool {
    a.definition == b.definition && a.dependencies == b.dependencies
}

/// Emits the planned changes for one surviving table.
#[allow(clippy::too_many_arguments)]
fn emit_table_changes(
    planner: &Planner<'_>,
    entity_id: EntityId,
    qualified: &str,
    entity: &DiagramEntity,
    source_diff: &TableDiff,
    edits: &LocalEdits,
    updates: &mut Vec<Update>,
    moves: &mut Vec<Move>,
    removals: &mut Vec<Removal>,
    conflicts: &mut Vec<Conflict>,
) {
    let take_source = planner.policy.edits == EditPolicy::TakeSource;
    let resolution = match planner.policy.edits {
        EditPolicy::TakeSource => ConflictResolution::TakeSource,
        EditPolicy::KeepLocalEdits => ConflictResolution::KeepLocal,
        EditPolicy::Ask => ConflictResolution::Pending,
    };
    let target = UpdateTarget::Entity(entity_id);

    // Schema move.
    if let Some((from, to)) = &source_diff.schema_change {
        if edits.schema_changed {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "schema moved on both sides (source {} -> {})",
                    render_opt(from),
                    render_opt(to)
                ),
            });
            if take_source {
                moves.push(Move {
                    entity: entity_id,
                    qualified_name: qualified.to_owned(),
                    kind: MoveKind::Schema {
                        from: from.clone(),
                        to: to.clone(),
                    },
                });
            }
        } else {
            moves.push(Move {
                entity: entity_id,
                qualified_name: qualified.to_owned(),
                kind: MoveKind::Schema {
                    from: from.clone(),
                    to: to.clone(),
                },
            });
        }
    }

    // Columns the source added (skip names the user added locally too).
    for column in &source_diff.added_columns {
        if edits
            .user_added_columns
            .contains(&planner.fold(&column.name))
        {
            continue;
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: Some(column.name.clone()),
            field: UpdateField::ColumnAdded,
            from: None,
            to: Some(render_added_column(column)),
        });
    }

    // Columns the source removed.
    for name in &source_diff.removed_columns {
        let Some(column_id) = diagram_column_id(entity, name, planner.dialect) else {
            // The user already removed or renamed it locally.
            continue;
        };
        let folded = planner.fold(name);
        let locally_changed = edits.changed_columns.contains_key(&folded)
            // A note pinned to the column is user content the cascade
            // would take — contested, like an edited column.
            || edits.note_anchored_columns.contains(&folded);
        if !locally_changed {
            removals.push(planner.column_removal(entity_id, column_id, name, qualified, false));
            continue;
        }
        match planner.policy.edits {
            EditPolicy::TakeSource => {
                removals.push(planner.column_removal(entity_id, column_id, name, qualified, false));
            }
            EditPolicy::KeepLocalEdits => {
                // The edited column survives; the entry is information.
                removals.push(planner.column_removal(entity_id, column_id, name, qualified, true));
            }
            EditPolicy::Ask => {
                conflicts.push(Conflict {
                    qualified_name: qualified.to_owned(),
                    entity: Some(entity_id),
                    kind: ConflictKind::SourceDeleted,
                    resolution: ConflictResolution::Pending,
                    detail: format!(
                        "the source deleted column `{name}` but the diagram has local edits on it"
                    ),
                });
            }
        }
    }

    // Column field changes.
    for change in &source_diff.column_changes {
        let folded = planner.fold(&change.name);
        let local_fields = edits.changed_columns.get(&folded);
        let contested = local_fields.is_some_and(|fields| fields.contains(&change.field));
        if contested {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "column `{}`: {} changed on both sides{}",
                    change.name,
                    change.field.label(),
                    if take_source {
                        "; source takes precedence"
                    } else {
                        ""
                    }
                ),
            });
            if !take_source {
                continue;
            }
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: Some(change.name.clone()),
            field: column_update_field(change.field),
            from: Some(change.from.clone()),
            to: Some(change.to.clone()),
        });
    }

    // Column reordering.
    for reorder in &source_diff.reorder {
        if edits.reordered_columns {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "column order changed on both sides (source moved `{}` to {})",
                    reorder.name, reorder.to
                ),
            });
            if !take_source {
                continue;
            }
        }
        moves.push(Move {
            entity: entity_id,
            qualified_name: qualified.to_owned(),
            kind: MoveKind::ColumnReorder {
                column: reorder.name.clone(),
                from: reorder.from,
                to: reorder.to,
            },
        });
    }

    // Constraints: added, removed, changed.
    for (label, detail) in &source_diff.added_constraints {
        if edits.user_added_constraints.contains(&planner.fold(label)) {
            continue;
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::ConstraintAdded,
            from: None,
            to: Some(detail.clone()),
        });
    }
    for (label, detail) in &source_diff.removed_constraints {
        if edits.removed_constraints.contains(&planner.fold(label)) {
            continue;
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::ConstraintRemoved,
            from: Some(detail.clone()),
            to: None,
        });
    }
    for (label, field, from, to) in &source_diff.changed_constraints {
        let contested = edits.changed_constraints.contains(&planner.fold(label));
        if contested {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "constraint `{label}`: {field} changed on both sides{}",
                    if take_source {
                        "; source takes precedence"
                    } else {
                        ""
                    }
                ),
            });
            if !take_source {
                continue;
            }
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::ConstraintChanged,
            from: Some(from.clone()),
            to: Some(to.clone()),
        });
    }

    // Indexes: added, removed, changed.
    for (label, detail) in &source_diff.added_indexes {
        if edits.user_added_indexes.contains(&planner.fold(label)) {
            continue;
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::IndexAdded,
            from: None,
            to: Some(detail.clone()),
        });
    }
    for (label, detail) in &source_diff.removed_indexes {
        if edits.removed_indexes.contains(&planner.fold(label)) {
            continue;
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::IndexRemoved,
            from: Some(detail.clone()),
            to: None,
        });
    }
    for (label, field, from, to) in &source_diff.changed_indexes {
        let contested = edits.changed_indexes.contains(&planner.fold(label));
        if contested {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "index `{label}`: {field} changed on both sides{}",
                    if take_source {
                        "; source takes precedence"
                    } else {
                        ""
                    }
                ),
            });
            if !take_source {
                continue;
            }
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::IndexChanged,
            from: Some(from.clone()),
            to: Some(to.clone()),
        });
    }

    // Table comment.
    if let Some((from, to)) = &source_diff.comment_change {
        if edits.comment_changed {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "comment changed on both sides{}",
                    if take_source {
                        "; source takes precedence"
                    } else {
                        ""
                    }
                ),
            });
            if !take_source {
                return;
            }
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: UpdateField::EntityComment,
            from: from.clone(),
            to: to.clone(),
        });
    }
}

/// Emits changes for objects whose source diff is a flat list of field
/// updates (views), with local-edit conflicts applied per field group.
#[allow(clippy::too_many_arguments)]
fn emit_flat_changes(
    planner: &Planner<'_>,
    entity_id: EntityId,
    qualified: &str,
    changes: Vec<FlatChange>,
    edits: &LocalEdits,
    updates: &mut Vec<Update>,
    conflicts: &mut Vec<Conflict>,
) {
    let take_source = planner.policy.edits == EditPolicy::TakeSource;
    let resolution = match planner.policy.edits {
        EditPolicy::TakeSource => ConflictResolution::TakeSource,
        EditPolicy::KeepLocalEdits => ConflictResolution::KeepLocal,
        EditPolicy::Ask => ConflictResolution::Pending,
    };
    let target = UpdateTarget::Entity(entity_id);
    for change in changes {
        // Contested fields: definition and comment can both carry local
        // edits; dependencies cannot be edited locally (they come from
        // the source catalog).
        let locally_edited = match change.field {
            UpdateField::ViewDefinition => edits.definition_changed,
            UpdateField::EntityComment => edits.comment_changed,
            _ => false,
        };
        if locally_edited {
            conflicts.push(Conflict {
                qualified_name: qualified.to_owned(),
                entity: Some(entity_id),
                kind: ConflictKind::SourceAndLocalChanged,
                resolution,
                detail: format!(
                    "{} changed on both sides{}",
                    change.field_label(),
                    if take_source {
                        "; source takes precedence"
                    } else {
                        ""
                    }
                ),
            });
            if !take_source {
                continue;
            }
        }
        updates.push(Update {
            target: target.clone(),
            qualified_name: qualified.to_owned(),
            column: None,
            field: change.field,
            from: change.from,
            to: change.to,
        });
    }
}

/// A flat (non-column-level) change: views and types.
struct FlatChange {
    field: UpdateField,
    from: Option<String>,
    to: Option<String>,
}

impl FlatChange {
    fn field_label(&self) -> &'static str {
        match self.field {
            UpdateField::ViewDefinition => "definition",
            UpdateField::ViewDependencies => "dependencies",
            UpdateField::EntityComment => "comment",
            UpdateField::TypeDefinition => "type definition",
            UpdateField::TypeDependencies => "type dependencies",
            _ => "field",
        }
    }
}

fn render_opt(value: &Option<String>) -> &str {
    match value {
        Some(value) => value.as_str(),
        None => "<absent>",
    }
}

fn render_added_column(column: &ImportedColumn) -> String {
    format!(
        "{} {}{}",
        column.name,
        column.normalized_type,
        if column.nullable { "" } else { " not null" }
    )
}

fn join_list(items: &[String]) -> String {
    items.join(", ")
}

/// Which column fields a diff touches, with labels for detail strings.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
enum ColumnField {
    Type,
    RawType,
    Length,
    Precision,
    Scale,
    Nullable,
    Default,
    Generation,
    Collation,
    Comment,
}

impl ColumnField {
    fn label(&self) -> &'static str {
        match self {
            ColumnField::Type => "type",
            ColumnField::RawType => "raw type",
            ColumnField::Length => "length",
            ColumnField::Precision => "precision",
            ColumnField::Scale => "scale",
            ColumnField::Nullable => "nullability",
            ColumnField::Default => "default",
            ColumnField::Generation => "generation",
            ColumnField::Collation => "collation",
            ColumnField::Comment => "comment",
        }
    }
}

fn column_update_field(field: ColumnField) -> UpdateField {
    match field {
        ColumnField::Type => UpdateField::ColumnType,
        ColumnField::RawType => UpdateField::ColumnRawType,
        ColumnField::Length => UpdateField::ColumnLength,
        ColumnField::Precision => UpdateField::ColumnPrecision,
        ColumnField::Scale => UpdateField::ColumnScale,
        ColumnField::Nullable => UpdateField::ColumnNullable,
        ColumnField::Default => UpdateField::ColumnDefault,
        ColumnField::Generation => UpdateField::ColumnGeneration,
        ColumnField::Collation => UpdateField::ColumnCollation,
        ColumnField::Comment => UpdateField::ColumnComment,
    }
}

/// Fields where imported column `a` and imported column `b` differ.
fn column_field_diffs(a: &ImportedColumn, b: &ImportedColumn) -> Vec<ColumnField> {
    let mut fields = Vec::new();
    if a.normalized_type != b.normalized_type {
        fields.push(ColumnField::Type);
    }
    if a.raw_type != b.raw_type {
        fields.push(ColumnField::RawType);
    }
    if a.length != b.length {
        fields.push(ColumnField::Length);
    }
    if a.precision != b.precision {
        fields.push(ColumnField::Precision);
    }
    if a.scale != b.scale {
        fields.push(ColumnField::Scale);
    }
    if a.nullable != b.nullable {
        fields.push(ColumnField::Nullable);
    }
    if a.default != b.default {
        fields.push(ColumnField::Default);
    }
    if a.generation != b.generation {
        fields.push(ColumnField::Generation);
    }
    if a.collation != b.collation {
        fields.push(ColumnField::Collation);
    }
    if a.comment != b.comment {
        fields.push(ColumnField::Comment);
    }
    fields
}

fn field_value(column: &ImportedColumn, field: ColumnField) -> String {
    match field {
        ColumnField::Type => column.normalized_type.clone(),
        ColumnField::RawType => column.raw_type.clone(),
        ColumnField::Length => render_option(column.length.as_ref()),
        ColumnField::Precision => render_option(column.precision.as_ref()),
        ColumnField::Scale => render_option(column.scale.as_ref()),
        ColumnField::Nullable => column.nullable.to_string(),
        ColumnField::Default => render_option(column.default.as_ref()),
        ColumnField::Generation => render_option(column.generation.as_ref()),
        ColumnField::Collation => render_option(column.collation.as_ref()),
        ColumnField::Comment => render_option(column.comment.as_ref()),
    }
}

fn render_option<T: std::fmt::Debug>(value: Option<&T>) -> String {
    match value {
        Some(value) => format!("{value:?}"),
        None => "<absent>".to_owned(),
    }
}

/// Local edits the diagram carries relative to the baseline import —
/// computed from the diagram's own content; no extra bookkeeping.
struct LocalEdits {
    /// Any local edit at all.
    any: bool,
    /// Columns the user added (folded names).
    user_added_columns: BTreeSet<String>,
    /// Columns the user changed, by folded name, with the changed fields.
    changed_columns: BTreeMap<String, BTreeSet<ColumnField>>,
    /// Baseline columns the user removed (folded names).
    removed_columns: BTreeSet<String>,
    /// The user reordered columns.
    reordered_columns: bool,
    /// Constraints the user added (folded labels).
    user_added_constraints: BTreeSet<String>,
    /// Constraints the user changed (folded labels).
    changed_constraints: BTreeSet<String>,
    /// Constraints the user removed (folded labels).
    removed_constraints: BTreeSet<String>,
    /// Indexes the user added (folded names).
    user_added_indexes: BTreeSet<String>,
    /// Indexes the user changed (folded names).
    changed_indexes: BTreeSet<String>,
    /// Indexes the user removed (folded names).
    removed_indexes: BTreeSet<String>,
    /// The user changed the entity comment.
    comment_changed: bool,
    /// The user changed the view/entity definition.
    definition_changed: bool,
    /// The user changed the entity's schema assignment.
    schema_changed: bool,
    /// The user renamed the entity.
    name_changed: bool,
    /// The user drew user-created or inferred relationships to/from this
    /// entity.
    user_relationships: bool,
    /// Notes anchored to the entity itself.
    anchored_entity_notes: usize,
    /// Columns carrying anchored notes (folded names) — user content the
    /// cascade would take, so removing those columns is contested.
    note_anchored_columns: BTreeSet<String>,
}

impl LocalEdits {
    fn new() -> Self {
        Self {
            any: false,
            user_added_columns: BTreeSet::new(),
            changed_columns: BTreeMap::new(),
            removed_columns: BTreeSet::new(),
            reordered_columns: false,
            user_added_constraints: BTreeSet::new(),
            changed_constraints: BTreeSet::new(),
            removed_constraints: BTreeSet::new(),
            user_added_indexes: BTreeSet::new(),
            changed_indexes: BTreeSet::new(),
            removed_indexes: BTreeSet::new(),
            comment_changed: false,
            definition_changed: false,
            schema_changed: false,
            name_changed: false,
            user_relationships: false,
            anchored_entity_notes: 0,
            note_anchored_columns: BTreeSet::new(),
        }
    }
}

/// Fast boolean check equivalent to `local_edits(...).any`, short-circuiting
/// on the first detected difference and avoiding `BTreeMap`/`BTreeSet`
/// allocations for unchanged entities.
fn has_any_local_edit(
    entity: &DiagramEntity,
    baseline: BaselineObject<'_>,
    diagram: &Diagram,
    dialect: Dialect,
    diag_idx: &DiagramIndexes,
) -> bool {
    let policy = dialect.identifier_policy();

    // Cheap O(1) entity-level checks first.
    if diag_idx.user_rel_entities.contains(&entity.id) {
        return true;
    }
    if diag_idx
        .entity_note_counts
        .get(&entity.id)
        .copied()
        .unwrap_or(0)
        > 0
    {
        return true;
    }

    let (baseline_comment, baseline_name, baseline_schema) = match baseline {
        BaselineObject::Table(table) => {
            (&table.comment, table.name.as_str(), table.schema.as_deref())
        }
        BaselineObject::View(view) => (&view.comment, view.name.as_str(), view.schema.as_deref()),
        BaselineObject::CustomType(custom_type) => (
            &None,
            custom_type.name.as_str(),
            custom_type.schema.as_deref(),
        ),
        BaselineObject::Placeholder(placeholder) => (
            &None,
            placeholder.name.as_str(),
            placeholder.schema.as_deref(),
        ),
    };
    if entity.comment != *baseline_comment {
        return true;
    }
    if let BaselineObject::View(view) = baseline
        && entity.definition != view.definition
    {
        return true;
    }
    if !policy.matches(&entity.name, baseline_name) {
        return true;
    }
    if let Some(baseline_schema) = baseline_schema {
        let entity_schema = diagram
            .schemas
            .get(&entity.schema)
            .map(|schema| schema.name.as_str());
        match entity_schema {
            Some(entity_schema) if policy.matches(entity_schema, baseline_schema) => {}
            _ => return true,
        }
    }

    if let Some(note_cols) = diag_idx.column_notes_by_entity.get(&entity.id)
        && note_cols
            .iter()
            .any(|cid| entity.column_data.contains_key(cid) && entity.columns.contains(cid))
    {
        return true;
    }

    let baseline_columns: &[ImportedColumn] = match baseline {
        BaselineObject::Table(table) => &table.columns,
        BaselineObject::View(view) => &view.columns,
        BaselineObject::CustomType(_) | BaselineObject::Placeholder(_) => &[],
    };

    if !baseline_columns.is_empty() {
        let mut fast_match = entity.columns.len() == baseline_columns.len();
        if fast_match {
            for (col_id, base_col) in entity.columns.iter().zip(baseline_columns.iter()) {
                let Some(diag_col) = entity.column_data.get(col_id) else {
                    fast_match = false;
                    break;
                };
                if !policy.matches(&diag_col.name, &base_col.name)
                    || model_column_differs(diag_col, base_col)
                {
                    fast_match = false;
                    break;
                }
            }
        }
        if !fast_match {
            let fold = |name: &str| policy.fold(name);
            let baseline_by_name: HashMap<String, &ImportedColumn> = baseline_columns
                .iter()
                .map(|column| (fold(&column.name), column))
                .collect();
            let diagram_by_name: HashMap<String, &sqlly_diagram_model::Column> = entity
                .columns
                .iter()
                .filter_map(|id| entity.column_data.get(id))
                .map(|column| (fold(&column.name), column))
                .collect();
            if baseline_by_name.len() != diagram_by_name.len() {
                return true;
            }
            for (folded, baseline_column) in &baseline_by_name {
                let Some(diagram_column) = diagram_by_name.get(folded) else {
                    return true;
                };
                if model_column_differs(diagram_column, baseline_column) {
                    return true;
                }
            }
            let baseline_order: Vec<String> = baseline_columns
                .iter()
                .map(|column| fold(&column.name))
                .collect();
            let diagram_order: Vec<String> = entity
                .columns
                .iter()
                .filter_map(|id| entity.column_data.get(id))
                .map(|column| fold(&column.name))
                .filter(|folded| baseline_by_name.contains_key(folded))
                .collect();
            if baseline_order.len() == diagram_order.len() && baseline_order != diagram_order {
                return true;
            }
        }
    }

    if let BaselineObject::Table(table) = baseline {
        if table.constraints.is_empty()
            && entity.constraints.is_empty()
            && table.indexes.is_empty()
            && entity.indexes.is_empty()
        {
            return false;
        }

        // Fast zero-allocation matching for the common case (<= 8 constraints / indexes).
        let constraints_matched = if table.constraints.is_empty() && entity.constraints.is_empty() {
            true
        } else if table.constraints.len() == entity.constraints.len()
            && table.constraints.len() <= 8
        {
            let mut used: u8 = 0;
            let mut all_ok = true;
            for dc in entity.constraints.values() {
                let dtag = diagram_constraint_tag(&dc.kind);
                let dname = dc.name.as_deref().unwrap_or("");
                let mut found = false;
                for (i, bc) in table.constraints.iter().enumerate() {
                    if (used & (1u8 << i)) != 0 {
                        continue;
                    }
                    if dto_constraint_tag(bc.kind) == dtag
                        && bc.name.as_deref().unwrap_or("") == dname
                        && dc.columns.len() == bc.columns.len()
                        && dc.columns.iter().zip(bc.columns.iter()).all(|(cid, bcol)| {
                            let dcol = entity
                                .column_data
                                .get(cid)
                                .map(|c| c.name.as_str())
                                .unwrap_or("");
                            policy.matches(dcol, bcol)
                        })
                        && !diagram_constraint_differs(dc, bc)
                    {
                        used |= 1u8 << i;
                        found = true;
                        break;
                    }
                }
                if !found {
                    all_ok = false;
                    break;
                }
            }
            all_ok
        } else {
            false
        };

        let indexes_matched = if table.indexes.is_empty() && entity.indexes.is_empty() {
            true
        } else if constraints_matched
            && table.indexes.len() == entity.indexes.len()
            && table.indexes.len() <= 8
        {
            let mut used: u8 = 0;
            let mut all_ok = true;
            for di in entity.indexes.values() {
                let mut found = false;
                for (i, bi) in table.indexes.iter().enumerate() {
                    if (used & (1u8 << i)) != 0 {
                        continue;
                    }
                    if policy.matches(&di.name, &bi.name)
                        && !diagram_index_differs_direct(di, bi, entity, policy)
                    {
                        used |= 1u8 << i;
                        found = true;
                        break;
                    }
                }
                if !found {
                    all_ok = false;
                    break;
                }
            }
            all_ok
        } else {
            false
        };

        if constraints_matched && indexes_matched {
            return false;
        }

        let fold = |name: &str| policy.fold(name);
        let names = ColumnNames::of(entity, dialect);

        if !constraints_matched {
            let baseline_keys: HashMap<String, &ImportedConstraint> = table
                .constraints
                .iter()
                .map(|constraint| (constraint_key(constraint, &fold), constraint))
                .collect();
            let diagram_keys: HashMap<String, &DiagramConstraint> = entity
                .constraints
                .values()
                .map(|constraint| (diagram_constraint_key(constraint, &names), constraint))
                .collect();
            if baseline_keys.len() != diagram_keys.len() {
                return true;
            }
            for (key, baseline_constraint) in &baseline_keys {
                let Some(diagram_constraint) = diagram_keys.get(key) else {
                    return true;
                };
                if diagram_constraint_differs(diagram_constraint, baseline_constraint) {
                    return true;
                }
            }
        }

        if !indexes_matched {
            let baseline_index_keys: HashMap<String, &ImportedIndex> = table
                .indexes
                .iter()
                .map(|index| (fold(&index.name), index))
                .collect();
            let diagram_index_keys: HashMap<String, &sqlly_diagram_model::Index> = entity
                .indexes
                .values()
                .map(|index| (fold(&index.name), index))
                .collect();
            if baseline_index_keys.len() != diagram_index_keys.len() {
                return true;
            }
            for (key, baseline_index) in &baseline_index_keys {
                let Some(diagram_index) = diagram_index_keys.get(key) else {
                    return true;
                };
                if diagram_index_differs(diagram_index, baseline_index, &names, &fold) {
                    return true;
                }
            }
        }
    }

    false
}

/// Computes the local edits of a diagram entity against its baseline
/// object.
///
/// Design-only signals: notes count as edits (they are user content the
/// cascade would take); area membership does not (it is pure layout, and
/// the cascade preview enumerates it anyway).
fn local_edits(
    entity: &DiagramEntity,
    baseline: BaselineObject<'_>,
    diagram: &Diagram,
    dialect: Dialect,
    diag_idx: &DiagramIndexes,
) -> LocalEdits {
    let policy = dialect.identifier_policy();
    let fold = |name: &str| policy.fold(name);
    let mut edits = LocalEdits::new();

    let baseline_columns: &[ImportedColumn] = match baseline {
        BaselineObject::Table(table) => &table.columns,
        BaselineObject::View(view) => &view.columns,
        BaselineObject::CustomType(_) | BaselineObject::Placeholder(_) => &[],
    };

    // Build folded column-name resolver ONCE per entity and reuse for column
    // edits, constraints, indexes, and column-anchored notes.
    let names = ColumnNames::of(entity, dialect);

    // Column-level edits.
    if !baseline_columns.is_empty() {
        let baseline_by_name: BTreeMap<String, &ImportedColumn> = baseline_columns
            .iter()
            .map(|column| (fold(&column.name), column))
            .collect();
        let diagram_by_name: HashMap<&str, &sqlly_diagram_model::Column> = entity
            .columns
            .iter()
            .filter_map(|id| {
                let col = entity.column_data.get(id)?;
                let folded = names.by_id.get(id)?;
                Some((folded.as_str(), col))
            })
            .collect();

        for (folded, baseline_column) in &baseline_by_name {
            match diagram_by_name.get(folded.as_str()) {
                None => {
                    edits.removed_columns.insert(folded.clone());
                }
                Some(diagram_column) => {
                    let changed = model_column_diffs(diagram_column, baseline_column);
                    if !changed.is_empty() {
                        edits
                            .changed_columns
                            .insert(folded.clone(), changed.into_iter().collect());
                    }
                }
            }
        }
        for &folded in diagram_by_name.keys() {
            if !baseline_by_name.contains_key(folded) {
                edits.user_added_columns.insert(folded.to_owned());
            }
        }

        // Local reordering: the diagram's column order restricted to
        // baseline columns, compared with the baseline ordinal order.
        let baseline_order: Vec<String> = baseline_columns
            .iter()
            .map(|column| fold(&column.name))
            .collect();
        let diagram_order: Vec<&str> = entity
            .columns
            .iter()
            .filter_map(|id| names.by_id.get(id).map(String::as_str))
            .filter(|folded| baseline_by_name.contains_key(*folded))
            .collect();
        if baseline_order.len() == diagram_order.len()
            && baseline_order
                .iter()
                .zip(diagram_order.iter())
                .any(|(b, d)| b.as_str() != *d)
        {
            edits.reordered_columns = true;
        }
    }

    // Constraint-level edits (tables only; view baselines have none).
    if let BaselineObject::Table(table) = baseline {
        let baseline_keys: BTreeMap<String, &ImportedConstraint> = table
            .constraints
            .iter()
            .map(|constraint| (constraint_key(constraint, &fold), constraint))
            .collect();
        let diagram_keys: BTreeMap<String, &DiagramConstraint> = entity
            .constraints
            .values()
            .map(|constraint| (diagram_constraint_key(constraint, &names), constraint))
            .collect();
        for (key, baseline_constraint) in &baseline_keys {
            match diagram_keys.get(key) {
                None => {
                    edits.removed_constraints.insert(key.clone());
                }
                Some(diagram_constraint) => {
                    if diagram_constraint_differs(diagram_constraint, baseline_constraint) {
                        edits.changed_constraints.insert(key.clone());
                    }
                }
            }
        }
        for key in diagram_keys.keys() {
            if !baseline_keys.contains_key(key) {
                edits.user_added_constraints.insert(key.clone());
            }
        }

        // Index-level edits.
        let baseline_index_keys: BTreeMap<String, &ImportedIndex> = table
            .indexes
            .iter()
            .map(|index| (fold(&index.name), index))
            .collect();
        let diagram_index_keys: BTreeMap<String, &sqlly_diagram_model::Index> = entity
            .indexes
            .values()
            .map(|index| (fold(&index.name), index))
            .collect();
        for (key, baseline_index) in &baseline_index_keys {
            match diagram_index_keys.get(key) {
                None => {
                    edits.removed_indexes.insert(key.clone());
                }
                Some(diagram_index) => {
                    if diagram_index_differs(diagram_index, baseline_index, &names, &fold) {
                        edits.changed_indexes.insert(key.clone());
                    }
                }
            }
        }
        for key in diagram_index_keys.keys() {
            if !baseline_index_keys.contains_key(key) {
                edits.user_added_indexes.insert(key.clone());
            }
        }
    }

    // Entity-level edits.
    let (baseline_comment, baseline_name, baseline_schema) = match baseline {
        BaselineObject::Table(table) => {
            (&table.comment, table.name.as_str(), table.schema.as_deref())
        }
        BaselineObject::View(view) => (&view.comment, view.name.as_str(), view.schema.as_deref()),
        BaselineObject::CustomType(custom_type) => (
            &None,
            custom_type.name.as_str(),
            custom_type.schema.as_deref(),
        ),
        BaselineObject::Placeholder(placeholder) => (
            &None,
            placeholder.name.as_str(),
            placeholder.schema.as_deref(),
        ),
    };
    if entity.comment != *baseline_comment {
        edits.comment_changed = true;
    }
    if let BaselineObject::View(view) = baseline
        && entity.definition != view.definition
    {
        edits.definition_changed = true;
    }
    if !policy.matches(&entity.name, baseline_name) {
        edits.name_changed = true;
    }
    // Schema assignment: compare the diagram schema's name with the
    // baseline schema segment of the qualified name.
    if let Some(baseline_schema) = baseline_schema {
        let entity_schema = diagram
            .schemas
            .get(&entity.schema)
            .map(|schema| schema.name.as_str());
        match entity_schema {
            Some(entity_schema) => {
                if !policy.matches(entity_schema, baseline_schema) {
                    edits.schema_changed = true;
                }
            }
            // The entity's schema is not in the diagram's schema map — a
            // dangling reference validation should catch; treat as a local
            // change so refresh never silently overwrites it.
            None => edits.schema_changed = true,
        }
    }

    // User relationships touching the entity (O(1) precomputed lookup).
    edits.user_relationships = diag_idx.user_rel_entities.contains(&entity.id);

    // Notes anchored to the entity or its columns (O(1) precomputed lookups).
    edits.anchored_entity_notes = diag_idx
        .entity_note_counts
        .get(&entity.id)
        .copied()
        .unwrap_or(0);
    if let Some(note_cols) = diag_idx.column_notes_by_entity.get(&entity.id) {
        for &note_column in note_cols {
            if let Some(folded) = names.by_id.get(&note_column) {
                edits.note_anchored_columns.insert(folded.clone());
            }
        }
    }

    edits.any = !edits.user_added_columns.is_empty()
        || !edits.changed_columns.is_empty()
        || !edits.removed_columns.is_empty()
        || edits.reordered_columns
        || !edits.user_added_constraints.is_empty()
        || !edits.changed_constraints.is_empty()
        || !edits.removed_constraints.is_empty()
        || !edits.user_added_indexes.is_empty()
        || !edits.changed_indexes.is_empty()
        || !edits.removed_indexes.is_empty()
        || edits.comment_changed
        || edits.definition_changed
        || edits.schema_changed
        || edits.name_changed
        || edits.user_relationships
        || edits.anchored_entity_notes > 0
        || !edits.note_anchored_columns.is_empty();
    edits
}

/// Matching key for an imported constraint: kind, folded name (empty for
/// anonymous), folded column list. Diagram constraints produce the same
/// shape via [`diagram_constraint_key`].
fn constraint_key(constraint: &ImportedConstraint, fold: &dyn Fn(&str) -> String) -> String {
    format!(
        "{:?}|{}|{}",
        dto_constraint_tag(constraint.kind),
        constraint.name.as_deref().unwrap_or(""),
        constraint
            .columns
            .iter()
            .map(|c| fold(c))
            .collect::<Vec<_>>()
            .join(",")
    )
}

/// Folded column names of one entity, for matching diagram records
/// (ID-keyed) against import records (name-keyed).
struct ColumnNames<'a> {
    by_id: HashMap<ColumnId, String>,
    marker: std::marker::PhantomData<&'a ()>,
}

impl ColumnNames<'_> {
    /// Builds the resolver from a diagram entity under `dialect`'s fold.
    fn of(entity: &DiagramEntity, dialect: Dialect) -> Self {
        let policy = dialect.identifier_policy();
        let mut by_id = HashMap::with_capacity(entity.columns.len());
        for column_id in &entity.columns {
            if let Some(column) = entity.column_data.get(column_id) {
                by_id.insert(*column_id, policy.fold(&column.name));
            }
        }
        Self {
            by_id,
            marker: std::marker::PhantomData,
        }
    }

    /// The folded name of a diagram column, or `""` for unknown ids.
    fn name_str(&self, column: ColumnId) -> &str {
        self.by_id.get(&column).map(String::as_str).unwrap_or("")
    }
}

/// Matching key for a diagram constraint, mirroring
/// [`constraint_key`]'s shape so the two key sets are comparable.
fn diagram_constraint_key(constraint: &DiagramConstraint, names: &ColumnNames<'_>) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(48);
    let _ = write!(
        out,
        "{:?}|{}|",
        diagram_constraint_tag(&constraint.kind),
        constraint.name.as_deref().unwrap_or("")
    );
    for (idx, &col_id) in constraint.columns.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(names.name_str(col_id));
    }
    out
}

/// True when the diagram constraint's comparable fields differ from the
/// baseline constraint's.
fn diagram_constraint_differs(diagram: &DiagramConstraint, baseline: &ImportedConstraint) -> bool {
    if diagram.expression != baseline.expression {
        return true;
    }
    if diagram.enforcement != baseline.enforcement {
        return true;
    }
    if let (
        sqlly_diagram_model::ConstraintKind::ForeignKey {
            on_delete: diagram_delete,
            on_update: diagram_update,
            ..
        },
        crate::dto::ImportedConstraintKind::ForeignKey,
    ) = (&diagram.kind, baseline.kind)
        && (*diagram_delete != baseline.on_delete || *diagram_update != baseline.on_update)
    {
        return true;
    }
    false
}

/// True when the diagram index's comparable fields differ from the
/// baseline index's. Diagram key members and INCLUDE columns resolve to
/// folded names through `names`; import-side names fold through `fold`
/// (the same dialect policy).
fn diagram_index_differs(
    diagram: &sqlly_diagram_model::Index,
    baseline: &ImportedIndex,
    names: &ColumnNames<'_>,
    fold: &dyn Fn(&str) -> String,
) -> bool {
    if diagram.unique != baseline.unique
        || diagram.method != baseline.method
        || diagram.predicate != baseline.predicate
        || diagram.keys.len() != baseline.keys.len()
        || diagram.includes.len() != baseline.includes.len()
    {
        return true;
    }
    for (dk, bk) in diagram.keys.iter().zip(baseline.keys.iter()) {
        if dk.direction != bk.direction {
            return true;
        }
        if dk.expression.as_deref().unwrap_or("") != bk.expression.as_deref().unwrap_or("") {
            return true;
        }
        let d_col = dk.column.map(|c| names.name_str(c)).unwrap_or("");
        match bk.column.as_deref() {
            None => {
                if !d_col.is_empty() {
                    return true;
                }
            }
            Some(b_col) => {
                if d_col != fold(b_col) {
                    return true;
                }
            }
        }
    }
    for (&d_inc, b_inc) in diagram.includes.iter().zip(baseline.includes.iter()) {
        if names.name_str(d_inc) != fold(b_inc) {
            return true;
        }
    }
    false
}

/// Zero-allocation counterpart of `diagram_index_differs` that resolves column
/// names directly from `entity.column_data` without building `ColumnNames`.
fn diagram_index_differs_direct(
    diagram: &sqlly_diagram_model::Index,
    baseline: &ImportedIndex,
    entity: &DiagramEntity,
    policy: sqlly_diagram_model::IdentifierPolicy,
) -> bool {
    if diagram.unique != baseline.unique
        || diagram.method != baseline.method
        || diagram.predicate != baseline.predicate
        || diagram.keys.len() != baseline.keys.len()
        || diagram.includes.len() != baseline.includes.len()
    {
        return true;
    }
    for (dk, bk) in diagram.keys.iter().zip(baseline.keys.iter()) {
        if dk.direction != bk.direction {
            return true;
        }
        if dk.expression.as_deref().unwrap_or("") != bk.expression.as_deref().unwrap_or("") {
            return true;
        }
        let d_col = dk
            .column
            .and_then(|cid| entity.column_data.get(&cid))
            .map(|c| c.name.as_str())
            .unwrap_or("");
        let b_col = bk.column.as_deref().unwrap_or("");
        if !policy.matches(d_col, b_col) {
            return true;
        }
    }
    for (&d_inc, b_inc) in diagram.includes.iter().zip(baseline.includes.iter()) {
        let d_col = entity
            .column_data
            .get(&d_inc)
            .map(|c| c.name.as_str())
            .unwrap_or("");
        if !policy.matches(d_col, b_inc) {
            return true;
        }
    }
    false
}

/// True when the diagram column and the imported (baseline) column differ on
/// any comparable field (zero-allocation counterpart of `model_column_diffs`).
fn model_column_differs(diagram: &sqlly_diagram_model::Column, imported: &ImportedColumn) -> bool {
    diagram.normalized_type != imported.normalized_type
        || diagram.raw_type != imported.raw_type
        || diagram.length != imported.length
        || diagram.precision != imported.precision
        || diagram.scale != imported.scale
        || diagram.nullable != imported.nullable
        || diagram.default != imported.default
        || diagram.generation != imported.generation
        || diagram.collation != imported.collation
        || diagram.comment != imported.comment
}

/// Fields where the diagram column and the imported (baseline) column
/// differ — the user's local edits.
fn model_column_diffs(
    diagram: &sqlly_diagram_model::Column,
    imported: &ImportedColumn,
) -> Vec<ColumnField> {
    let mut fields = Vec::new();
    if diagram.normalized_type != imported.normalized_type {
        fields.push(ColumnField::Type);
    }
    if diagram.raw_type != imported.raw_type {
        fields.push(ColumnField::RawType);
    }
    if diagram.length != imported.length {
        fields.push(ColumnField::Length);
    }
    if diagram.precision != imported.precision {
        fields.push(ColumnField::Precision);
    }
    if diagram.scale != imported.scale {
        fields.push(ColumnField::Scale);
    }
    if diagram.nullable != imported.nullable {
        fields.push(ColumnField::Nullable);
    }
    if diagram.default != imported.default {
        fields.push(ColumnField::Default);
    }
    if diagram.generation != imported.generation {
        fields.push(ColumnField::Generation);
    }
    if diagram.collation != imported.collation {
        fields.push(ColumnField::Collation);
    }
    if diagram.comment != imported.comment {
        fields.push(ColumnField::Comment);
    }
    fields
}

/// Finds a diagram column id by folded name.
fn diagram_column_id(entity: &DiagramEntity, name: &str, dialect: Dialect) -> Option<ColumnId> {
    let fold = |name: &str| dialect.identifier_policy().fold(name);
    let folded = fold(name);
    entity
        .columns
        .iter()
        .filter_map(|id| entity.column_data.get(id).map(|column| (*id, column)))
        .find(|(_, column)| fold(&column.name) == folded)
        .map(|(id, _)| id)
}

/// The source-side diff of one surviving table.
struct TableDiff {
    schema_change: Option<(Option<String>, Option<String>)>,
    added_columns: Vec<ImportedColumn>,
    removed_columns: Vec<String>,
    column_changes: Vec<ColumnChange>,
    reorder: Vec<ColumnReorder>,
    added_constraints: Vec<(String, String)>,
    removed_constraints: Vec<(String, String)>,
    changed_constraints: Vec<(String, String, String, String)>,
    added_indexes: Vec<(String, String)>,
    removed_indexes: Vec<(String, String)>,
    changed_indexes: Vec<(String, String, String, String)>,
    comment_change: Option<(Option<String>, Option<String>)>,
}

impl TableDiff {
    fn any(&self) -> bool {
        self.schema_change.is_some()
            || !self.added_columns.is_empty()
            || !self.removed_columns.is_empty()
            || !self.column_changes.is_empty()
            || !self.reorder.is_empty()
            || !self.added_constraints.is_empty()
            || !self.removed_constraints.is_empty()
            || !self.changed_constraints.is_empty()
            || !self.added_indexes.is_empty()
            || !self.removed_indexes.is_empty()
            || !self.changed_indexes.is_empty()
            || self.comment_change.is_some()
    }

    fn compute(baseline: &ImportedTable, current: &ImportedTable, dialect: Dialect) -> Self {
        let fold = |name: &str| dialect.identifier_policy().fold(name);

        let schema_change = if baseline.schema != current.schema {
            Some((baseline.schema.clone(), current.schema.clone()))
        } else {
            None
        };

        let baseline_columns: BTreeMap<String, &ImportedColumn> = baseline
            .columns
            .iter()
            .map(|column| (fold(&column.name), column))
            .collect();
        let current_columns: BTreeMap<String, &ImportedColumn> = current
            .columns
            .iter()
            .map(|column| (fold(&column.name), column))
            .collect();

        let mut added_columns = Vec::new();
        let mut column_changes = Vec::new();
        for (folded, current_column) in &current_columns {
            match baseline_columns.get(folded) {
                None => added_columns.push((*current_column).clone()),
                Some(baseline_column) => {
                    for field in column_field_diffs(baseline_column, current_column) {
                        column_changes.push(ColumnChange {
                            name: current_column.name.clone(),
                            field,
                            from: field_value(baseline_column, field),
                            to: field_value(current_column, field),
                        });
                    }
                }
            }
        }
        let removed_columns: Vec<String> = baseline_columns
            .iter()
            .filter(|(folded, _)| !current_columns.contains_key(*folded))
            .map(|(_, column)| column.name.clone())
            .collect();

        let mut reorder = Vec::new();
        for current_column in &current.columns {
            if let Some(baseline_column) = baseline_columns.get(&fold(&current_column.name))
                && baseline_column.ordinal != current_column.ordinal
            {
                reorder.push(ColumnReorder {
                    name: current_column.name.clone(),
                    from: baseline_column.ordinal,
                    to: current_column.ordinal,
                });
            }
        }

        // Constraint sets, keyed like the local-edit comparison.
        let constraint_key = |constraint: &ImportedConstraint| {
            let fold_fn = fold;
            format!(
                "{:?}|{}|{}",
                dto_constraint_tag(constraint.kind),
                constraint.name.clone().unwrap_or_default(),
                constraint
                    .columns
                    .iter()
                    .map(|c| fold_fn(c))
                    .collect::<Vec<_>>()
                    .join(",")
            )
        };
        let baseline_constraints: BTreeMap<String, &ImportedConstraint> = baseline
            .constraints
            .iter()
            .map(|constraint| (constraint_key(constraint), constraint))
            .collect();
        let current_constraints: BTreeMap<String, &ImportedConstraint> = current
            .constraints
            .iter()
            .map(|constraint| (constraint_key(constraint), constraint))
            .collect();

        let mut added_constraints = Vec::new();
        let mut changed_constraints = Vec::new();
        for (key, current_constraint) in &current_constraints {
            match baseline_constraints.get(key) {
                None => {
                    added_constraints.push((key.clone(), render_constraint(current_constraint)))
                }
                Some(baseline_constraint) => {
                    if let Some((field, from, to)) =
                        constraint_field_change(baseline_constraint, current_constraint)
                    {
                        changed_constraints.push((key.clone(), field, from, to));
                    }
                }
            }
        }
        let removed_constraints: Vec<(String, String)> = baseline_constraints
            .iter()
            .filter(|(key, _)| !current_constraints.contains_key(*key))
            .map(|(key, constraint)| (key.clone(), render_constraint(constraint)))
            .collect();

        // Index sets by folded name.
        let baseline_index_map: BTreeMap<String, &ImportedIndex> = baseline
            .indexes
            .iter()
            .map(|index| (fold(&index.name), index))
            .collect();
        let current_index_map: BTreeMap<String, &ImportedIndex> = current
            .indexes
            .iter()
            .map(|index| (fold(&index.name), index))
            .collect();
        let mut added_indexes = Vec::new();
        let mut changed_indexes = Vec::new();
        for (key, current_index) in &current_index_map {
            match baseline_index_map.get(key) {
                None => added_indexes.push((key.clone(), render_index(current_index))),
                Some(baseline_index) => {
                    if let Some((field, from, to)) =
                        index_field_change(baseline_index, current_index)
                    {
                        changed_indexes.push((key.clone(), field, from, to));
                    }
                }
            }
        }
        let removed_indexes: Vec<(String, String)> = baseline_index_map
            .iter()
            .filter(|(key, _)| !current_index_map.contains_key(*key))
            .map(|(key, index)| (key.clone(), render_index(index)))
            .collect();

        let comment_change = if baseline.comment != current.comment {
            Some((baseline.comment.clone(), current.comment.clone()))
        } else {
            None
        };

        Self {
            schema_change,
            added_columns,
            removed_columns,
            column_changes,
            reorder,
            added_constraints,
            removed_constraints,
            changed_constraints,
            added_indexes,
            removed_indexes,
            changed_indexes,
            comment_change,
        }
    }
}

fn render_constraint(constraint: &ImportedConstraint) -> String {
    let target = constraint
        .references
        .as_ref()
        .map(|reference| format!(" -> {}({})", reference.table, reference.columns.join(", ")))
        .unwrap_or_default();
    format!(
        "{} {} ({}){}{}",
        match constraint.kind {
            crate::dto::ImportedConstraintKind::PrimaryKey => "primary key",
            crate::dto::ImportedConstraintKind::ForeignKey => "foreign key",
            crate::dto::ImportedConstraintKind::Unique => "unique",
            crate::dto::ImportedConstraintKind::Check => "check",
        },
        constraint
            .name
            .clone()
            .unwrap_or_else(|| "<anonymous>".to_owned()),
        constraint.columns.join(", "),
        target,
        constraint
            .expression
            .as_ref()
            .map(|expression| format!(" {expression}"))
            .unwrap_or_default()
    )
}

/// The changed field of two constraints that share a key, if any.
fn constraint_field_change(
    baseline: &ImportedConstraint,
    current: &ImportedConstraint,
) -> Option<(String, String, String)> {
    let (field, changed) = if baseline.references != current.references {
        ("reference", true)
    } else if baseline.enforcement != current.enforcement {
        ("enforcement", true)
    } else if baseline.on_delete != current.on_delete {
        ("on_delete", true)
    } else if baseline.on_update != current.on_update {
        ("on_update", true)
    } else if baseline.expression != current.expression {
        ("expression", true)
    } else {
        ("", false)
    };
    if !changed {
        return None;
    }
    let from = match field {
        "reference" => baseline
            .references
            .as_ref()
            .map(|r| format!("{}({})", r.table, r.columns.join(", "))),
        "enforcement" => Some(format!("{:?}", baseline.enforcement)),
        "on_delete" => Some(format!("{:?}", baseline.on_delete)),
        "on_update" => Some(format!("{:?}", baseline.on_update)),
        _ => baseline.expression.clone(),
    }
    .unwrap_or_else(|| "<absent>".to_owned());
    let to = match field {
        "reference" => current
            .references
            .as_ref()
            .map(|r| format!("{}({})", r.table, r.columns.join(", "))),
        "enforcement" => Some(format!("{:?}", current.enforcement)),
        "on_delete" => Some(format!("{:?}", current.on_delete)),
        "on_update" => Some(format!("{:?}", current.on_update)),
        _ => current.expression.clone(),
    }
    .unwrap_or_else(|| "<absent>".to_owned());
    Some((field.to_owned(), from, to))
}

fn render_index(index: &ImportedIndex) -> String {
    let keys: Vec<String> = index
        .keys
        .iter()
        .map(|key| {
            key.column
                .clone()
                .unwrap_or_else(|| key.expression.clone().unwrap_or_default())
        })
        .collect();
    format!(
        "index {} on ({}){}{}",
        index.name,
        keys.join(", "),
        if index.unique { " unique" } else { "" },
        index
            .predicate
            .as_ref()
            .map(|predicate| format!(" where {predicate}"))
            .unwrap_or_default()
    )
}

/// The changed field of two indexes that share a name, if any.
fn index_field_change(
    baseline: &ImportedIndex,
    current: &ImportedIndex,
) -> Option<(String, String, String)> {
    let (field, changed) = if baseline.keys != current.keys {
        ("keys", true)
    } else if baseline.includes != current.includes {
        ("includes", true)
    } else if baseline.predicate != current.predicate {
        ("predicate", true)
    } else if baseline.unique != current.unique {
        ("unique", true)
    } else if baseline.method != current.method {
        ("method", true)
    } else if baseline.primary != current.primary {
        ("primary", true)
    } else {
        ("", false)
    };
    if !changed {
        return None;
    }
    let (from, to) = match field {
        "keys" => (
            render_index_keys(&baseline.keys),
            render_index_keys(&current.keys),
        ),
        "includes" => (baseline.includes.join(", "), current.includes.join(", ")),
        "predicate" => (
            baseline
                .predicate
                .clone()
                .unwrap_or_else(|| "<absent>".to_owned()),
            current
                .predicate
                .clone()
                .unwrap_or_else(|| "<absent>".to_owned()),
        ),
        "unique" => (baseline.unique.to_string(), current.unique.to_string()),
        "method" => (
            baseline
                .method
                .clone()
                .unwrap_or_else(|| "<absent>".to_owned()),
            current
                .method
                .clone()
                .unwrap_or_else(|| "<absent>".to_owned()),
        ),
        _ => (baseline.primary.to_string(), current.primary.to_string()),
    };
    Some((field.to_owned(), from, to))
}

fn render_index_keys(keys: &[crate::dto::ImportedIndexKey]) -> String {
    keys.iter()
        .map(|key| {
            key.column
                .clone()
                .unwrap_or_else(|| key.expression.clone().unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// The source-side diff of one surviving view.
struct ViewDiff {
    definition_change: Option<(Option<String>, Option<String>)>,
    dependencies_change: Option<(Vec<String>, Vec<String>)>,
    comment_change: Option<(Option<String>, Option<String>)>,
}

impl ViewDiff {
    fn compute(baseline: &ImportedView, current: &ImportedView) -> Self {
        Self {
            definition_change: if baseline.definition != current.definition {
                Some((baseline.definition.clone(), current.definition.clone()))
            } else {
                None
            },
            dependencies_change: if baseline.dependencies != current.dependencies {
                Some((baseline.dependencies.clone(), current.dependencies.clone()))
            } else {
                None
            },
            comment_change: if baseline.comment != current.comment {
                Some((baseline.comment.clone(), current.comment.clone()))
            } else {
                None
            },
        }
    }

    fn updates(&self) -> Vec<FlatChange> {
        let mut updates = Vec::new();
        if let Some((from, to)) = &self.definition_change {
            updates.push(FlatChange {
                field: UpdateField::ViewDefinition,
                from: from.clone(),
                to: to.clone(),
            });
        }
        if let Some((from, to)) = &self.dependencies_change {
            updates.push(FlatChange {
                field: UpdateField::ViewDependencies,
                from: Some(join_list(from)),
                to: Some(join_list(to)),
            });
        }
        if let Some((from, to)) = &self.comment_change {
            updates.push(FlatChange {
                field: UpdateField::EntityComment,
                from: from.clone(),
                to: to.clone(),
            });
        }
        updates
    }
}

/// The source-side diff of one surviving user-defined type.
struct TypeDiff {
    definition_change: Option<(Option<String>, Option<String>)>,
    dependencies_change: Option<(Vec<String>, Vec<String>)>,
}

impl TypeDiff {
    fn compute(baseline: &ImportedCustomType, current: &ImportedCustomType) -> Self {
        Self {
            definition_change: if baseline.definition != current.definition {
                Some((baseline.definition.clone(), current.definition.clone()))
            } else {
                None
            },
            dependencies_change: if baseline.dependencies != current.dependencies {
                Some((baseline.dependencies.clone(), current.dependencies.clone()))
            } else {
                None
            },
        }
    }

    fn updates(&self) -> Vec<(UpdateField, Option<String>, Option<String>)> {
        let mut updates = Vec::new();
        if let Some((from, to)) = &self.definition_change {
            updates.push((UpdateField::TypeDefinition, from.clone(), to.clone()));
        }
        if let Some((from, to)) = &self.dependencies_change {
            updates.push((
                UpdateField::TypeDependencies,
                Some(join_list(from)),
                Some(join_list(to)),
            ));
        }
        updates
    }
}

struct ColumnChange {
    name: String,
    field: ColumnField,
    from: String,
    to: String,
}

struct ColumnReorder {
    name: String,
    from: u32,
    to: u32,
}
