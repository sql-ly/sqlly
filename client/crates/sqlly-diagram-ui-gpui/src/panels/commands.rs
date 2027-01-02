//! Staged commands for SQLLY Diagram Studio.
//!
//! The UI never mutates canonical document state (Spec §1): every panel
//! action builds [`Operation`]s and submits them through
//! [`DiagramSession::submit_with_id`], which pre-checks the batch against the
//! confirmed document, predicts its effect into the optimistic overlay and
//! queues the intent. This module is the single place that builds the
//! operations the panels stage — the canvas builds its own (moves, drags,
//! relationship creation) against the same contract.
//!
//! Each submission returns a [`StagedSubmission`] carrying the engine's
//! inverse operations, computed against the pre-submit confirmed state with
//! the same reducer the session pre-checks with. The studio feeds those pairs
//! into the [`UndoHistory`](crate::panels::history::UndoHistory).

use std::collections::{BTreeMap, BTreeSet};

use sqlly_diagram_client::engine_api::{
    self, AreaChange, ColumnField, ColumnPatch, ConstraintChange, DiagramError, EntityField,
    EntityPatch, EntityPosition, IndexChange, NoteChange, Operation, PresentationChange, Reducer,
    SchemaChange, TypeChange,
};
use sqlly_diagram_client::{ClientError, DiagramSession};
use sqlly_diagram_geometry::layout::{LayoutMode, LayoutOptions};
use sqlly_diagram_io::sql::DiagnosticSeverity;
use sqlly_diagram_model::{
    Area, AreaId, Column, ColumnId, CommandId, Constraint, ConstraintId, ConstraintKind,
    CustomType, CustomTypeKind, DefaultExpr, Dialect, DisplayMode, EnforcementMeta, Entity,
    EntityId, EntityKind, GenerationKind, Index, IndexId, IndexKey, LogicalPx, NameComparison,
    Note, NoteId, NoteStyle, Point as ModelPoint, Provenance, Rect as ModelRect, Relationship,
    RelationshipId, Rgba8, Schema, SchemaId, TypeId,
};
use uuid::Uuid;

/// Why a panel action could not be staged.
#[derive(Debug, Clone)]
pub enum StageError {
    /// The referenced object is gone from the optimistic document (a stale
    /// list or inspector; the panels refresh on the next pump).
    Missing,
    /// The session refused the batch (not open, resync, local rejection).
    Session(ClientError),
}

impl StageError {
    /// The machine-readable rejection behind the error, when the session
    /// produced one.
    #[must_use]
    pub fn code(&self) -> Option<&'static str> {
        match self {
            StageError::Missing => None,
            StageError::Session(ClientError::RejectedLocally(error)) => Some(error.code()),
            StageError::Session(_) => None,
        }
    }
}

impl From<ClientError> for StageError {
    fn from(error: ClientError) -> Self {
        StageError::Session(error)
    }
}

/// A batch the studio staged: the command id the session assigned, the
/// operations submitted and the engine's inverse operations for undo.
#[derive(Clone, Debug, PartialEq)]
pub struct StagedSubmission {
    /// The idempotency key `submit_with_id` accepted.
    pub command_id: CommandId,
    /// The entity the batch primarily acts on, when it acts on one.
    pub subject: Option<EntityId>,
    /// The submitted operations (also the redo batch).
    pub operations: Vec<Operation>,
    /// The engine's inverse operations (the undo batch).
    pub inverse_ops: Vec<Operation>,
}

/// Submits `operations` as one editor action and computes the undo pair.
///
/// The inverse is derived with the engine's reference reducer against the
/// pre-submit confirmed state — the same state, and the same reducer, the
/// session's local pre-check runs, so a submission either succeeds here and
/// is predicted, or fails before anything is queued.
///
/// # Errors
///
/// [`StageError::Session`] when the session cannot accept batches
/// ([`ClientError::NotOpen`], [`ClientError::ResyncInProgress`]) or the
/// pre-check rejects the batch ([`ClientError::RejectedLocally`]) — the UI
/// surfaces it and nothing is queued.
pub fn submit_staged(
    session: &mut DiagramSession,
    subject: Option<EntityId>,
    operations: Vec<Operation>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let command_id = CommandId::new(Uuid::new_v4());
    submit_staged_with_id(session, command_id, subject, operations, now_ms)
}

/// [`submit_staged`] with a caller-chosen command id (tests use
/// deterministic ids).
///
/// # Errors
///
/// See [`submit_staged`].
pub fn submit_staged_with_id(
    session: &mut DiagramSession,
    command_id: CommandId,
    subject: Option<EntityId>,
    operations: Vec<Operation>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let diagram_id = session.diagram_id().ok_or(StageError::Missing)?;
    // The inverse against the pre-submit optimistic state. Fast-path
    // `MoveEntities` without cloning the diagram or hashing; for all other
    // operations use `apply_optimistic_in_place` on a single working copy to
    // avoid computing a wasted SHA-256 `canonical_hash`.
    let inverse_ops = if let [Operation::MoveEntities(positions)] = operations.as_slice()
        && let Some(fast_inv) = fast_move_entities_inverse(session.optimistic(), positions)
    {
        fast_inv
    } else {
        let batch = engine_api::CommandBatch {
            diagram_id,
            command_id,
            actor: session.actor(),
            base_revision: session.confirmed_revision(),
            operations: operations.clone(),
            preconditions: Vec::new(),
        };
        let mut working = session.optimistic().clone();
        Reducer
            .apply_optimistic_in_place(&mut working, &batch, false)
            .map_err(ClientError::RejectedLocally)?
    };

    session.submit_with_id(command_id, operations.clone(), Vec::new(), now_ms)?;
    Ok(StagedSubmission {
        command_id,
        subject,
        operations,
        inverse_ops,
    })
}

/// Computes the exact undo inverse for a single `MoveEntities` batch in O(k)
/// without cloning the diagram or running `canonical_hash`. Returns `None`
/// when the batch is empty or references a missing entity so the full reducer
/// produces the canonical error.
fn fast_move_entities_inverse(
    diagram: &sqlly_diagram_model::Diagram,
    positions: &[EntityPosition],
) -> Option<Vec<Operation>> {
    if positions.is_empty() {
        return None;
    }
    for pos in positions {
        if !diagram.entities.contains_key(&pos.entity) {
            return None;
        }
    }
    let mut first_seen: BTreeMap<EntityId, Option<ModelPoint>> = BTreeMap::new();
    for pos in positions {
        first_seen
            .entry(pos.entity)
            .or_insert_with(|| diagram.layout.positions.get(&pos.entity).copied());
    }
    let mut restore_positions = Vec::new();
    let mut clear_positions = Vec::new();
    for (entity, prior) in first_seen {
        match prior {
            Some(position) => restore_positions.push(EntityPosition { entity, position }),
            None => clear_positions.push(entity),
        }
    }
    let mut inverse = Vec::with_capacity(2);
    if !clear_positions.is_empty() {
        inverse.push(Operation::SetPresentation(PresentationChange {
            clear_positions,
            ..PresentationChange::default()
        }));
    }
    if !restore_positions.is_empty() {
        inverse.push(Operation::MoveEntities(restore_positions));
    }
    inverse.reverse();
    Some(inverse)
}

/// The first schema in canonical order, if the diagram has one.
#[must_use]
pub fn first_schema(session: &DiagramSession) -> Option<SchemaId> {
    session.optimistic().schemas.keys().next().copied()
}

/// A fresh client-side identifier (Spec §4: IDs are generated on the client
/// or import adapter and validated by the engine).
#[must_use]
pub fn fresh_id<D: From<Uuid>>() -> D {
    D::from(Uuid::new_v4())
}

/// The next free `prefix_N` name under `taken`, case-insensitively; the
/// default names are unique under either collation policy.
fn next_free_name(prefix: &str, taken: &dyn Fn(&str) -> bool) -> String {
    for suffix in 1.. {
        let candidate = format!("{prefix}_{suffix}");
        if !taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("the loop returns from its first free candidate")
}

/// Default column type: the dialect-neutral SQLLY name; user-created columns
/// start here and the type is edited in the inspector.
const DEFAULT_COLUMN_TYPE: &str = "integer";

fn missing() -> StageError {
    StageError::Missing
}

/// Default schema name for a blank diagram in `dialect`.
#[must_use]
pub const fn default_schema_name(dialect: Dialect) -> &'static str {
    match dialect {
        Dialect::SqlServer => "dbo",
        Dialect::Postgres | Dialect::CockroachDb => "public",
        Dialect::Sqlite => "main",
        Dialect::MySql | Dialect::MariaDb | Dialect::ClickHouse => "default",
    }
}

/// Builds a fresh table entity named `entity_name` inside `schema`, starting
/// with a single non-nullable `id` column.
fn build_default_entity(schema: SchemaId, entity_name: String) -> Entity {
    let entity_id = fresh_id::<EntityId>();
    let column_id = fresh_id::<ColumnId>();
    Entity {
        id: entity_id,
        schema,
        kind: EntityKind::Table,
        name: entity_name,
        columns: vec![column_id],
        column_data: BTreeMap::from([(
            column_id,
            Column {
                id: column_id,
                name: "id".to_owned(),
                ordinal: 0,
                normalized_type: DEFAULT_COLUMN_TYPE.to_owned(),
                raw_type: DEFAULT_COLUMN_TYPE.to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
        )]),
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: None,
        definition: None,
        source_identity: None,
    }
}

/// Stages a new empty table in `schema`: name `entity_N` (unique within the
/// schema under a case-insensitive comparison, which both collation policies
/// accept), with a single `id` column so the card has a port to grow from.
/// The new entity becomes the selection.
///
/// # Errors
///
/// [`StageError::Missing`] when the schema does not exist;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_new_entity(
    session: &mut DiagramSession,
    schema: SchemaId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let diagram = session.optimistic();
    let Some(schema_record) = diagram.schemas.get(&schema) else {
        return Err(missing());
    };
    let schema_id = schema_record.id;
    let taken = |name: &str| {
        diagram.entities.values().any(|entity| {
            entity.schema == schema_id && entity.name.to_lowercase() == name.to_lowercase()
        })
    };
    let entity = build_default_entity(schema, next_free_name("entity", &taken));
    let entity_id = entity.id;
    let submission = submit_staged(
        session,
        Some(entity_id),
        vec![Operation::CreateEntity(entity)],
        now_ms,
    )?;
    // A new table is selected on creation, mirroring the canvas flow.
    session.stage_selection(vec![entity_id]);
    Ok(submission)
}

/// Stages a new table in the diagram's first schema, or — on a blank diagram
/// that has no schemas yet — creates the dialect's default schema (`public`,
/// `dbo`, `main`, or `default`) and the first table in one atomic batch.
///
/// # Errors
///
/// [`StageError::Missing`] when no diagram is bound to the session;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_new_entity_or_default_schema(
    session: &mut DiagramSession,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    if session.diagram_id().is_none() {
        return Err(missing());
    }
    if let Some(schema) = first_schema(session) {
        return stage_new_entity(session, schema, now_ms);
    }
    let dialect = session.optimistic().dialect;
    let schema_id = fresh_id::<SchemaId>();
    let schema = Schema {
        id: schema_id,
        source: None,
        name: default_schema_name(dialect).to_owned(),
        comment: None,
        comparison: NameComparison::from_dialect(dialect),
    };
    let entity = build_default_entity(schema_id, "entity_1".to_owned());
    let entity_id = entity.id;
    let submission = submit_staged(
        session,
        Some(entity_id),
        vec![
            Operation::SetSchema(SchemaChange::Set(schema)),
            Operation::CreateEntity(entity),
        ],
        now_ms,
    )?;
    session.stage_selection(vec![entity_id]);
    Ok(submission)
}

/// Stages a rename (the engine's whole-entity update for names).
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_rename_entity(
    session: &mut DiagramSession,
    entity: EntityId,
    new_name: String,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::RenameEntity {
            id: entity,
            name: new_name,
        }],
        now_ms,
    )
}

/// Stages a delete. The cascade is expanded by the engine into explicit
/// removals inside the same batch, so the committed event (and the undo
/// pair) is exact.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_entity(
    session: &mut DiagramSession,
    entity: EntityId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::DeleteEntity {
            id: entity,
            cascade: true,
        }],
        now_ms,
    )
}

/// Stages a new column on `entity`: name `column_N` (unique within the
/// entity), appended after the last existing column, nullable, of the
/// default type.
///
/// # Errors
///
/// [`StageError::Missing`] when the entity does not exist;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_add_column(
    session: &mut DiagramSession,
    entity: EntityId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let diagram = session.optimistic();
    let Some(record) = diagram.entities.get(&entity) else {
        return Err(missing());
    };
    let taken = |name: &str| {
        record
            .column_data
            .values()
            .any(|column| column.name.to_lowercase() == name.to_lowercase())
    };
    let column = Column {
        id: fresh_id::<ColumnId>(),
        name: next_free_name("column", &taken),
        ordinal: u32::try_from(record.columns.len()).unwrap_or(u32::MAX),
        normalized_type: DEFAULT_COLUMN_TYPE.to_owned(),
        raw_type: DEFAULT_COLUMN_TYPE.to_owned(),
        length: None,
        precision: None,
        scale: None,
        nullable: true,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    };
    let after = record.columns.last().copied();
    submit_staged(
        session,
        Some(entity),
        vec![Operation::InsertColumn {
            entity,
            column,
            after,
        }],
        now_ms,
    )
}

/// Stages a column rename through the masked column patch.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_rename_column(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    new_name: String,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateColumn {
            entity,
            id: column,
            patch: ColumnPatch {
                set_fields: vec![ColumnField::Name],
                name: Some(new_name),
                ..ColumnPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages a column type change. The canvas and the exports read the
/// normalized name and the sizes, so they change with the vendor spelling.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_column_type(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    raw_type: String,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let spec = sqlly_diagram_io::sql::read_type(&raw_type, session.optimistic().dialect);
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateColumn {
            entity,
            id: column,
            patch: ColumnPatch {
                set_fields: vec![
                    ColumnField::NormalizedType,
                    ColumnField::RawType,
                    ColumnField::Length,
                    ColumnField::Precision,
                    ColumnField::Scale,
                ],
                normalized_type: Some(spec.name),
                raw_type: Some(raw_type),
                length: spec.length,
                precision: spec.precision,
                scale: spec.scale,
                ..ColumnPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages a column nullability change.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_column_nullable(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    nullable: bool,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateColumn {
            entity,
            id: column,
            patch: ColumnPatch {
                set_fields: vec![ColumnField::Nullable],
                nullable: Some(nullable),
                ..ColumnPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages a column delete (cascade: dependents go with it, expanded into
/// explicit removals by the engine).
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_column(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::DeleteColumn {
            entity,
            id: column,
            cascade: true,
        }],
        now_ms,
    )
}

/// Stages a new secondary index over the entity's first column, named
/// `idx_N` (unique within the entity). An entity without columns has nothing
/// to index and reports [`StageError::Missing`].
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_add_index(
    session: &mut DiagramSession,
    entity: EntityId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let diagram = session.optimistic();
    let Some(record) = diagram.entities.get(&entity) else {
        return Err(missing());
    };
    let Some(&first_column) = record.columns.first() else {
        return Err(missing());
    };
    let taken = |name: &str| {
        record
            .indexes
            .values()
            .any(|index| index.name.to_lowercase() == name.to_lowercase())
    };
    let index = Index {
        id: fresh_id::<IndexId>(),
        name: next_free_name("idx", &taken),
        method: None,
        keys: vec![IndexKey {
            column: Some(first_column),
            direction: None,
            expression: None,
        }],
        includes: Vec::new(),
        predicate: None,
        unique: false,
        vendor_properties: std::collections::BTreeMap::new(),
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetIndex(IndexChange::Set { entity, index })],
        now_ms,
    )
}

/// Stages a new UNIQUE constraint over the entity's first column, named
/// `constraint_N`. An entity without columns reports [`StageError::Missing`].
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_add_unique_constraint(
    session: &mut DiagramSession,
    entity: EntityId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let diagram = session.optimistic();
    let Some(record) = diagram.entities.get(&entity) else {
        return Err(missing());
    };
    let Some(&first_column) = record.columns.first() else {
        return Err(missing());
    };
    let taken = |name: &str| {
        record.constraints.values().any(|constraint| {
            constraint
                .name
                .as_deref()
                .is_some_and(|existing| existing.to_lowercase() == name.to_lowercase())
        })
    };
    let constraint = Constraint {
        id: fresh_id::<ConstraintId>(),
        kind: ConstraintKind::Unique,
        columns: vec![first_column],
        name: Some(next_free_name("constraint", &taken)),
        expression: None,
        enforcement: EnforcementMeta::default(),
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetConstraint(ConstraintChange::Set {
            entity,
            constraint,
        })],
        now_ms,
    )
}

/// Stages the removal of one index.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_index(
    session: &mut DiagramSession,
    entity: EntityId,
    index: IndexId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetIndex(IndexChange::Remove {
            entity,
            id: index,
        })],
        now_ms,
    )
}

/// Stages the removal of one constraint.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_constraint(
    session: &mut DiagramSession,
    entity: EntityId,
    constraint: ConstraintId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetConstraint(ConstraintChange::Remove {
            entity,
            id: constraint,
        })],
        now_ms,
    )
}

/// Runs deterministic auto-layout over all visible entities in the optimistic
/// document and stages the resulting positions as a single undoable
/// `MoveEntities` batch. Returns `Ok(None)` when there are no visible entities
/// to lay out.
///
/// # Errors
///
/// [`StageError::Missing`] when no diagram is bound to the session;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_auto_layout(
    session: &mut DiagramSession,
    mode: LayoutMode,
    now_ms: u64,
) -> Result<Option<StagedSubmission>, StageError> {
    if session.diagram_id().is_none() {
        return Err(missing());
    }
    let moves: Vec<EntityPosition> = {
        let diagram = session.optimistic();
        let nodes: Vec<EntityId> = diagram.entities.keys().copied().collect();
        if nodes.is_empty() {
            return Ok(None);
        }
        let edges: Vec<(EntityId, EntityId)> = diagram
            .relationships
            .values()
            .map(|r| (r.source_entity, r.target_entity))
            .collect();
        let empty_drag = BTreeMap::new();
        let sizes = nodes
            .iter()
            .filter_map(|&id| {
                sqlly_diagram_scene::card_rect(diagram, id, &empty_drag).map(|rect| (id, rect.size))
            })
            .collect();
        let options = LayoutOptions {
            mode,
            hidden: session
                .view()
                .filters
                .hidden_entities
                .iter()
                .copied()
                .collect(),
            ..LayoutOptions::default()
        };
        let Ok(positions) =
            sqlly_diagram_geometry::layout::layout(&nodes, &edges, &sizes, &options, &|_| true)
        else {
            return Ok(None);
        };
        positions
            .into_iter()
            .map(|(entity, point)| EntityPosition {
                entity,
                position: ModelPoint {
                    x: LogicalPx(point.x.raw()),
                    y: LogicalPx(point.y.raw()),
                },
            })
            .collect()
    };
    if moves.is_empty() {
        return Ok(None);
    }
    submit_staged(session, None, vec![Operation::MoveEntities(moves)], now_ms).map(Some)
}

/// Duplicates the given entities with fresh IDs, `_copy` names, offset
/// positions, and cloned internal relationships between duplicated entities.
/// Selects the newly created entities.
///
/// # Errors
///
/// [`StageError::Missing`] when none of `entities` exist in the optimistic
/// document; [`StageError::Session`] per [`submit_staged`].
pub fn stage_duplicate_entities(
    session: &mut DiagramSession,
    entities: &[EntityId],
    offset: ModelPoint,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let diagram = session.optimistic();
    let mut source_ids = Vec::new();
    let mut seen = BTreeSet::new();
    for &id in entities {
        if seen.insert(id) && diagram.entities.contains_key(&id) {
            source_ids.push(id);
        }
    }
    if source_ids.is_empty() {
        return Err(missing());
    }

    let mut entity_map = BTreeMap::<EntityId, EntityId>::new();
    let mut column_map = BTreeMap::<ColumnId, ColumnId>::new();
    for &old_id in &source_ids {
        let new_id = fresh_id::<EntityId>();
        entity_map.insert(old_id, new_id);
        if let Some(ent) = diagram.entities.get(&old_id) {
            for &old_col in &ent.columns {
                column_map.insert(old_col, fresh_id::<ColumnId>());
            }
            for &old_col in ent.column_data.keys() {
                column_map
                    .entry(old_col)
                    .or_insert_with(fresh_id::<ColumnId>);
            }
        }
    }

    // Track allocated lowercase names per schema so batch duplicates never collide.
    let mut allocated_names: BTreeMap<SchemaId, BTreeSet<String>> = BTreeMap::new();
    for existing in diagram.entities.values() {
        allocated_names
            .entry(existing.schema)
            .or_default()
            .insert(existing.name.to_lowercase());
    }

    let mut operations = Vec::new();
    let mut moves = Vec::new();
    let mut presentation = PresentationChange::default();
    let mut new_ids = Vec::with_capacity(source_ids.len());

    for &old_id in &source_ids {
        let orig = &diagram.entities[&old_id];
        let new_id = entity_map[&old_id];
        new_ids.push(new_id);

        let schema_names = allocated_names.entry(orig.schema).or_default();
        let base_copy = format!("{}_copy", orig.name);
        let new_name = if !schema_names.contains(&base_copy.to_lowercase()) {
            base_copy
        } else {
            let mut suffix = 2usize;
            loop {
                let candidate = format!("{}_copy_{suffix}", orig.name);
                if !schema_names.contains(&candidate.to_lowercase()) {
                    break candidate;
                }
                suffix += 1;
            }
        };
        schema_names.insert(new_name.to_lowercase());

        let new_columns: Vec<ColumnId> = orig
            .columns
            .iter()
            .map(|c| column_map.get(c).copied().unwrap_or(*c))
            .collect();
        let mut new_column_data = BTreeMap::new();
        for (old_cid, col) in &orig.column_data {
            let new_cid = column_map.get(old_cid).copied().unwrap_or(*old_cid);
            let mut cloned_col = col.clone();
            cloned_col.id = new_cid;
            new_column_data.insert(new_cid, cloned_col);
        }

        let mut new_constraints = BTreeMap::new();
        for constraint in orig.constraints.values() {
            let new_con_id = fresh_id::<ConstraintId>();
            let mut cloned_con = constraint.clone();
            cloned_con.id = new_con_id;
            cloned_con.columns = constraint
                .columns
                .iter()
                .map(|c| column_map.get(c).copied().unwrap_or(*c))
                .collect();
            if let ConstraintKind::ForeignKey {
                ref_entity,
                ref_columns,
                on_delete,
                on_update,
            } = &constraint.kind
            {
                let mapped_entity = entity_map.get(ref_entity).copied().unwrap_or(*ref_entity);
                let mapped_cols = ref_columns
                    .iter()
                    .map(|c| column_map.get(c).copied().unwrap_or(*c))
                    .collect();
                cloned_con.kind = ConstraintKind::ForeignKey {
                    ref_entity: mapped_entity,
                    ref_columns: mapped_cols,
                    on_delete: *on_delete,
                    on_update: *on_update,
                };
            }
            new_constraints.insert(new_con_id, cloned_con);
        }

        let mut new_indexes = BTreeMap::new();
        for index in orig.indexes.values() {
            let new_idx_id = fresh_id::<IndexId>();
            let mut cloned_idx = index.clone();
            cloned_idx.id = new_idx_id;
            for key in &mut cloned_idx.keys {
                key.column = key.column.map(|c| column_map.get(&c).copied().unwrap_or(c));
            }
            cloned_idx.includes = index
                .includes
                .iter()
                .map(|c| column_map.get(c).copied().unwrap_or(*c))
                .collect();
            new_indexes.insert(new_idx_id, cloned_idx);
        }

        let cloned_entity = Entity {
            id: new_id,
            schema: orig.schema,
            kind: orig.kind,
            name: new_name,
            columns: new_columns,
            column_data: new_column_data,
            constraints: new_constraints,
            indexes: new_indexes,
            comment: orig.comment.clone(),
            definition: orig.definition.clone(),
            source_identity: None,
        };
        operations.push(Operation::CreateEntity(cloned_entity));

        let orig_pos = diagram
            .layout
            .positions
            .get(&old_id)
            .copied()
            .unwrap_or(ModelPoint::ORIGIN);
        moves.push(EntityPosition {
            entity: new_id,
            position: ModelPoint {
                x: LogicalPx(orig_pos.x.0.saturating_add(offset.x.0)),
                y: LogicalPx(orig_pos.y.0.saturating_add(offset.y.0)),
            },
        });

        if let Some(&mode) = diagram.layout.display_modes.get(&old_id) {
            presentation.display_modes.insert(new_id, mode);
        }
        if let Some(&color) = diagram.layout.entity_colors.get(&old_id) {
            presentation.entity_colors.insert(new_id, color);
        }
        if let Some(&size) = diagram.layout.sizes.get(&old_id) {
            presentation.sizes.insert(new_id, size);
        }
    }

    if !moves.is_empty() {
        operations.push(Operation::MoveEntities(moves));
    }
    if !presentation.is_empty() {
        operations.push(Operation::SetPresentation(presentation));
    }

    // Clone relationships whose endpoints are both inside the duplicated set.
    for rel in diagram.relationships.values() {
        if let (Some(&new_src), Some(&new_tgt)) = (
            entity_map.get(&rel.source_entity),
            entity_map.get(&rel.target_entity),
        ) {
            let cloned_rel = Relationship {
                id: fresh_id::<RelationshipId>(),
                source_entity: new_src,
                target_entity: new_tgt,
                column_pairs: rel
                    .column_pairs
                    .iter()
                    .map(|(s, t)| {
                        (
                            column_map.get(s).copied().unwrap_or(*s),
                            column_map.get(t).copied().unwrap_or(*t),
                        )
                    })
                    .collect(),
                kind: rel.kind,
                cardinality: rel.cardinality,
                on_delete: rel.on_delete,
                on_update: rel.on_update,
                provenance: Provenance::UserCreated,
                constraint_name: None,
            };
            operations.push(Operation::CreateRelationship(cloned_rel));
        }
    }

    let submission = submit_staged(session, new_ids.first().copied(), operations, now_ms)?;
    session.stage_selection(new_ids);
    Ok(submission)
}

/// Stages moving `entity` into `schema`.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_change_entity_schema(
    session: &mut DiagramSession,
    entity: EntityId,
    schema: SchemaId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateEntity {
            id: entity,
            patch: EntityPatch {
                set_fields: vec![EntityField::Schema],
                schema: Some(schema),
                ..EntityPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages updating or clearing `entity`'s comment.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_entity_comment(
    session: &mut DiagramSession,
    entity: EntityId,
    comment: Option<String>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let cleaned = comment.and_then(|s| {
        let t = s.trim().to_owned();
        (!t.is_empty()).then_some(t)
    });
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateEntity {
            id: entity,
            patch: EntityPatch {
                set_fields: vec![EntityField::Comment],
                comment: cleaned,
                ..EntityPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages updating or clearing `entity`'s SQL definition (views / materialized views).
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_entity_definition(
    session: &mut DiagramSession,
    entity: EntityId,
    definition: Option<String>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let cleaned = definition.and_then(|s| {
        let t = s.trim().to_owned();
        (!t.is_empty()).then_some(t)
    });
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateEntity {
            id: entity,
            patch: EntityPatch {
                set_fields: vec![EntityField::Definition],
                definition: cleaned,
                ..EntityPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages switching `entity`'s shared display mode (`Expanded` / `Compact`).
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_entity_display_mode(
    session: &mut DiagramSession,
    entity: EntityId,
    mode: DisplayMode,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let change = PresentationChange {
        display_modes: [(entity, mode)].into_iter().collect(),
        ..PresentationChange::default()
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetPresentation(change)],
        now_ms,
    )
}

/// Stages setting or clearing `entity`'s shared header accent color.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_entity_color(
    session: &mut DiagramSession,
    entity: EntityId,
    color: Option<Rgba8>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let change = match color {
        Some(rgba) => PresentationChange {
            entity_colors: [(entity, rgba)].into_iter().collect(),
            ..PresentationChange::default()
        },
        None => PresentationChange::clear_entity_color(entity),
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetPresentation(change)],
        now_ms,
    )
}

/// Stages moving `column` within `entity`'s column order by `delta` positions
/// (negative moves up, positive moves down).
///
/// # Errors
///
/// [`StageError::Missing`] when the entity or column does not exist or the move
/// would leave the order unchanged; [`StageError::Session`] per [`submit_staged`].
pub fn stage_reorder_column(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    delta: isize,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let columns = {
        let diagram = session.optimistic();
        let Some(record) = diagram.entities.get(&entity) else {
            return Err(missing());
        };
        let Some(pos) = record.columns.iter().position(|c| *c == column) else {
            return Err(missing());
        };
        if record.columns.len() < 2 || delta == 0 {
            return Err(missing());
        }
        let max_idx = (record.columns.len() - 1) as isize;
        let target = (pos as isize + delta).clamp(0, max_idx) as usize;
        if target == pos {
            return Err(missing());
        }
        let mut next = record.columns.clone();
        let moved = next.remove(pos);
        next.insert(target, moved);
        next
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::ReorderColumns { entity, columns }],
        now_ms,
    )
}

/// Stages updating or clearing a column's default expression.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_column_default(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    default_expr: Option<String>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let default = default_expr.and_then(|s| {
        let t = s.trim().to_owned();
        (!t.is_empty()).then_some(DefaultExpr::Expression(t))
    });
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateColumn {
            entity,
            id: column,
            patch: ColumnPatch {
                set_fields: vec![ColumnField::Default],
                default,
                ..ColumnPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages updating or clearing a column's comment.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_set_column_comment(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    comment: Option<String>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let cleaned = comment.and_then(|s| {
        let t = s.trim().to_owned();
        (!t.is_empty()).then_some(t)
    });
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateColumn {
            entity,
            id: column,
            patch: ColumnPatch {
                set_fields: vec![ColumnField::Comment],
                comment: cleaned,
                ..ColumnPatch::default()
            },
        }],
        now_ms,
    )
}

/// Toggles primary-key membership for `column` on `entity` (creates, updates,
/// or removes the entity's primary-key constraint).
///
/// # Errors
///
/// [`StageError::Missing`] when the entity or column does not exist;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_toggle_column_pk(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let op = {
        let diagram = session.optimistic();
        let Some(record) = diagram.entities.get(&entity) else {
            return Err(missing());
        };
        if !record.column_data.contains_key(&column) {
            return Err(missing());
        }
        if let Some(existing_pk) = record
            .constraints
            .values()
            .find(|c| c.kind == ConstraintKind::PrimaryKey)
        {
            let mut updated = existing_pk.clone();
            if let Some(pos) = updated.columns.iter().position(|c| *c == column) {
                updated.columns.remove(pos);
            } else {
                updated.columns.push(column);
            }
            if updated.columns.is_empty() {
                Operation::SetConstraint(ConstraintChange::Remove {
                    entity,
                    id: updated.id,
                })
            } else {
                Operation::SetConstraint(ConstraintChange::Set {
                    entity,
                    constraint: updated,
                })
            }
        } else {
            let constraint = Constraint {
                id: fresh_id::<ConstraintId>(),
                kind: ConstraintKind::PrimaryKey,
                columns: vec![column],
                name: Some(format!("pk_{}", record.name)),
                expression: None,
                enforcement: EnforcementMeta::default(),
            };
            Operation::SetConstraint(ConstraintChange::Set { entity, constraint })
        }
    };
    submit_staged(session, Some(entity), vec![op], now_ms)
}

/// Toggles a single-column UNIQUE constraint for `column` on `entity`.
///
/// # Errors
///
/// [`StageError::Missing`] when the entity or column does not exist;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_toggle_column_unique(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let op = {
        let diagram = session.optimistic();
        let Some(record) = diagram.entities.get(&entity) else {
            return Err(missing());
        };
        let Some(col_record) = record.column_data.get(&column) else {
            return Err(missing());
        };
        if let Some(existing_uq) = record
            .constraints
            .values()
            .find(|c| c.kind == ConstraintKind::Unique && c.columns.as_slice() == [column])
        {
            Operation::SetConstraint(ConstraintChange::Remove {
                entity,
                id: existing_uq.id,
            })
        } else {
            let taken = |name: &str| {
                record.constraints.values().any(|c| {
                    c.name
                        .as_deref()
                        .is_some_and(|existing| existing.to_lowercase() == name.to_lowercase())
                })
            };
            let base = format!("uq_{}", col_record.name);
            let name = if !taken(&base) {
                base
            } else {
                next_free_name(&base, &taken)
            };
            let constraint = Constraint {
                id: fresh_id::<ConstraintId>(),
                kind: ConstraintKind::Unique,
                columns: vec![column],
                name: Some(name),
                expression: None,
                enforcement: EnforcementMeta::default(),
            };
            Operation::SetConstraint(ConstraintChange::Set { entity, constraint })
        }
    };
    submit_staged(session, Some(entity), vec![op], now_ms)
}

/// Toggles `GenerationKind::Identity` on `column` (`Identity` ↔ `None`).
///
/// # Errors
///
/// [`StageError::Missing`] when the entity or column does not exist;
/// [`StageError::Session`] per [`submit_staged`].
pub fn stage_toggle_column_identity(
    session: &mut DiagramSession,
    entity: EntityId,
    column: ColumnId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let next_generation = {
        let diagram = session.optimistic();
        let Some(record) = diagram.entities.get(&entity) else {
            return Err(missing());
        };
        let Some(col_record) = record.column_data.get(&column) else {
            return Err(missing());
        };
        if col_record.generation == Some(GenerationKind::Identity) {
            None
        } else {
            Some(GenerationKind::Identity)
        }
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::UpdateColumn {
            entity,
            id: column,
            patch: ColumnPatch {
                set_fields: vec![ColumnField::Generation],
                generation: next_generation,
                ..ColumnPatch::default()
            },
        }],
        now_ms,
    )
}

/// Stages a new CHECK constraint on `entity` with SQL predicate `expression`.
///
/// # Errors
///
/// [`StageError::Missing`] when the entity does not exist or `expression` is
/// blank; [`StageError::Session`] per [`submit_staged`].
pub fn stage_add_check_constraint(
    session: &mut DiagramSession,
    entity: EntityId,
    expression: String,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let trimmed = expression.trim().to_owned();
    if trimmed.is_empty() {
        return Err(missing());
    }
    let constraint = {
        let diagram = session.optimistic();
        let Some(record) = diagram.entities.get(&entity) else {
            return Err(missing());
        };
        let taken = |name: &str| {
            record.constraints.values().any(|c| {
                c.name
                    .as_deref()
                    .is_some_and(|existing| existing.to_lowercase() == name.to_lowercase())
            })
        };
        Constraint {
            id: fresh_id::<ConstraintId>(),
            kind: ConstraintKind::Check,
            columns: Vec::new(),
            name: Some(next_free_name("chk", &taken)),
            expression: Some(trimmed),
            enforcement: EnforcementMeta::default(),
        }
    };
    submit_staged(
        session,
        Some(entity),
        vec![Operation::SetConstraint(ConstraintChange::Set {
            entity,
            constraint,
        })],
        now_ms,
    )
}

/// Stages replacing a relationship record wholesale.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_update_relationship(
    session: &mut DiagramSession,
    relationship: Relationship,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let subject = Some(relationship.source_entity);
    submit_staged(
        session,
        subject,
        vec![Operation::UpdateRelationship(relationship)],
        now_ms,
    )
}

/// Stages deleting a relationship by id.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_relationship(
    session: &mut DiagramSession,
    id: RelationshipId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::DeleteRelationship(id)],
        now_ms,
    )
}

/// Default accent color for newly created notes (warm amber).
const DEFAULT_NOTE_COLOR: Rgba8 = Rgba8::new(250, 204, 21, 255);
/// Default accent color for newly created areas (sky blue).
const DEFAULT_AREA_COLOR: Rgba8 = Rgba8::new(59, 130, 246, 255);

/// Stages creating a new free-standing note at `rect`.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_add_note(
    session: &mut DiagramSession,
    rect: ModelRect,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let note = Note {
        id: fresh_id::<NoteId>(),
        text: "Note".to_owned(),
        anchor: None,
        style: NoteStyle {
            color: DEFAULT_NOTE_COLOR,
            ..NoteStyle::default()
        },
        rect,
    };
    submit_staged(
        session,
        None,
        vec![Operation::SetNote(NoteChange::Set(note))],
        now_ms,
    )
}

/// Stages updating an existing note.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_update_note(
    session: &mut DiagramSession,
    note: Note,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::SetNote(NoteChange::Set(note))],
        now_ms,
    )
}

/// Stages deleting a note by id.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_note(
    session: &mut DiagramSession,
    id: NoteId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::SetNote(NoteChange::Remove(id))],
        now_ms,
    )
}

/// Stages creating a new named area covering `rect` with `members`.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_add_area(
    session: &mut DiagramSession,
    members: Vec<EntityId>,
    rect: ModelRect,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let name = {
        let diagram = session.optimistic();
        let taken = |candidate: &str| {
            diagram
                .areas
                .values()
                .any(|a| a.name.to_lowercase() == candidate.to_lowercase())
        };
        next_free_name("area", &taken)
    };
    let area = Area {
        id: fresh_id::<AreaId>(),
        parent: None,
        name,
        color: DEFAULT_AREA_COLOR,
        members,
        rect,
        collapsed: false,
    };
    submit_staged(
        session,
        None,
        vec![Operation::SetArea(AreaChange::Set(area))],
        now_ms,
    )
}

/// Stages updating an existing area.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_update_area(
    session: &mut DiagramSession,
    area: Area,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::SetArea(AreaChange::Set(area))],
        now_ms,
    )
}

/// Stages deleting an area by id.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_area(
    session: &mut DiagramSession,
    id: AreaId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::SetArea(AreaChange::Remove(id))],
        now_ms,
    )
}

/// Stages creating a new custom type (defaulting to an enum) in `schema`.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_add_custom_type(
    session: &mut DiagramSession,
    schema: Option<SchemaId>,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    let name = {
        let diagram = session.optimistic();
        let taken = |candidate: &str| {
            diagram
                .custom_types
                .values()
                .any(|ct| ct.schema == schema && ct.name.to_lowercase() == candidate.to_lowercase())
        };
        next_free_name("type", &taken)
    };
    let ct = CustomType {
        id: fresh_id::<TypeId>(),
        schema,
        name,
        kind: CustomTypeKind::Enum,
        definition: Some("value_1, value_2".to_owned()),
        dependencies: Vec::new(),
    };
    submit_staged(
        session,
        None,
        vec![Operation::SetCustomType(TypeChange::Set(ct))],
        now_ms,
    )
}

/// Stages updating an existing custom type.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_update_custom_type(
    session: &mut DiagramSession,
    ct: CustomType,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::SetCustomType(TypeChange::Set(ct))],
        now_ms,
    )
}

/// Stages deleting a custom type by id.
///
/// # Errors
///
/// See [`submit_staged`].
pub fn stage_delete_custom_type(
    session: &mut DiagramSession,
    id: TypeId,
    now_ms: u64,
) -> Result<StagedSubmission, StageError> {
    submit_staged(
        session,
        None,
        vec![Operation::SetCustomType(TypeChange::Remove(id))],
        now_ms,
    )
}

/// Parses DBML text, reconciles schemas/entities/relationships/custom types/
/// notes/areas against the current optimistic diagram while preserving existing
/// entity positions where names match, and submits one atomic undoable batch.
///
/// Returns `(submission, diagnostic_count)`.
///
/// # Errors
///
/// [`StageError::Missing`] when no diagram is bound; [`StageError::Session`]
/// when DBML parsing reports an error-severity diagnostic, produces no changes,
/// or the session rejects the batch.
pub fn stage_apply_dbml(
    session: &mut DiagramSession,
    dbml: &str,
    now_ms: u64,
) -> Result<(StagedSubmission, usize), StageError> {
    if session.diagram_id().is_none() {
        return Err(missing());
    }
    let existing = session.optimistic().clone();
    let synced = sqlly_diagram_io::dbml::sync_dbml(&existing, dbml);
    if let Some(err) = synced
        .diagnostics
        .iter()
        .find(|d| d.severity == DiagnosticSeverity::Error)
    {
        return Err(StageError::Session(ClientError::RejectedLocally(
            DiagramError::InvalidOperation(format!(
                "DBML error at {}:{}: {}",
                err.line, err.column, err.message
            )),
        )));
    }
    let diag_count = synced.diagnostics.len();
    let target = synced.diagram;
    let ops = diff_diagrams_to_operations(&existing, &target);
    let submission = submit_staged(session, None, ops, now_ms)?;
    Ok((submission, diag_count))
}

/// Builds a dependency-ordered list of engine operations that transforms
/// `existing` into `target` while preserving layout positions for surviving
/// entities.
fn diff_diagrams_to_operations(
    existing: &sqlly_diagram_model::Diagram,
    target: &sqlly_diagram_model::Diagram,
) -> Vec<Operation> {
    let mut ops = Vec::new();

    // 1. Upsert new/updated schemas first so new entities can reference them.
    for (sid, schema) in &target.schemas {
        if existing.schemas.get(sid) != Some(schema) {
            ops.push(Operation::SetSchema(SchemaChange::Set(schema.clone())));
        }
    }

    // Track removed entities & removed columns on surviving entities so
    // relationships referencing them are removed cleanly before entity/column deletes.
    let removed_entities: BTreeSet<EntityId> = existing
        .entities
        .keys()
        .copied()
        .filter(|eid| !target.entities.contains_key(eid))
        .collect();
    let mut removed_columns: BTreeSet<(EntityId, ColumnId)> = BTreeSet::new();
    for (eid, old_ent) in &existing.entities {
        if let Some(new_ent) = target.entities.get(eid) {
            for cid in old_ent.column_data.keys() {
                if !new_ent.column_data.contains_key(cid) {
                    removed_columns.insert((*eid, *cid));
                }
            }
        }
    }

    // 2. Delete removed relationships and any relationship that references a
    //    removed entity/column (those will be recreated if still in `target`).
    let mut pre_deleted_rels = BTreeSet::new();
    for (rid, old_rel) in &existing.relationships {
        let touches_removed = removed_entities.contains(&old_rel.source_entity)
            || removed_entities.contains(&old_rel.target_entity)
            || old_rel.column_pairs.iter().any(|(s, t)| {
                removed_columns.contains(&(old_rel.source_entity, *s))
                    || removed_columns.contains(&(old_rel.target_entity, *t))
            });
        if !target.relationships.contains_key(rid) || touches_removed {
            ops.push(Operation::DeleteRelationship(*rid));
            pre_deleted_rels.insert(*rid);
        }
    }

    // 3. Delete removed notes and areas.
    for nid in existing.notes.keys() {
        if !target.notes.contains_key(nid) {
            ops.push(Operation::SetNote(NoteChange::Remove(*nid)));
        }
    }
    for aid in existing.areas.keys() {
        if !target.areas.contains_key(aid) {
            ops.push(Operation::SetArea(AreaChange::Remove(*aid)));
        }
    }

    // 4. Remove deleted constraints & indexes on surviving entities BEFORE
    //    entity/column deletion so cascades cannot double-remove them.
    for (eid, old_ent) in &existing.entities {
        let Some(new_ent) = target.entities.get(eid) else {
            continue;
        };
        for cid in old_ent.constraints.keys() {
            if !new_ent.constraints.contains_key(cid) {
                ops.push(Operation::SetConstraint(ConstraintChange::Remove {
                    entity: *eid,
                    id: *cid,
                }));
            }
        }
        for iid in old_ent.indexes.keys() {
            if !new_ent.indexes.contains_key(iid) {
                ops.push(Operation::SetIndex(IndexChange::Remove {
                    entity: *eid,
                    id: *iid,
                }));
            }
        }
    }

    // 5. Delete removed entities.
    for &eid in &removed_entities {
        ops.push(Operation::DeleteEntity {
            id: eid,
            cascade: true,
        });
    }

    // 6. Create newly added entities (collect them for initial positioning).
    let mut new_entity_ids = Vec::new();
    for (eid, new_ent) in &target.entities {
        if !existing.entities.contains_key(eid) {
            ops.push(Operation::CreateEntity(new_ent.clone()));
            new_entity_ids.push(*eid);
        }
    }

    // 7. Update surviving entities (rename, metadata patch, columns, constraints, indexes).
    for (eid, new_ent) in &target.entities {
        let Some(old_ent) = existing.entities.get(eid) else {
            continue;
        };
        if old_ent.name != new_ent.name {
            ops.push(Operation::RenameEntity {
                id: *eid,
                name: new_ent.name.clone(),
            });
        }
        let mut epatch = EntityPatch::default();
        if old_ent.schema != new_ent.schema {
            epatch.set_fields.push(EntityField::Schema);
            epatch.schema = Some(new_ent.schema);
        }
        if old_ent.kind != new_ent.kind {
            epatch.set_fields.push(EntityField::Kind);
            epatch.kind = Some(new_ent.kind);
        }
        if old_ent.comment != new_ent.comment {
            epatch.set_fields.push(EntityField::Comment);
            epatch.comment = new_ent.comment.clone();
        }
        if old_ent.definition != new_ent.definition {
            epatch.set_fields.push(EntityField::Definition);
            epatch.definition = new_ent.definition.clone();
        }
        if !epatch.is_empty() {
            ops.push(Operation::UpdateEntity {
                id: *eid,
                patch: epatch,
            });
        }

        // Delete removed columns.
        let mut current_order = old_ent.columns.clone();
        for cid in old_ent.column_data.keys() {
            if !new_ent.column_data.contains_key(cid) {
                ops.push(Operation::DeleteColumn {
                    entity: *eid,
                    id: *cid,
                    cascade: false,
                });
                current_order.retain(|c| c != cid);
            }
        }

        // Insert newly added columns (appending after current tail), then reorder if needed.
        for &cid in &new_ent.columns {
            if !old_ent.column_data.contains_key(&cid)
                && let Some(col) = new_ent.column_data.get(&cid)
            {
                let after = current_order.last().copied();
                ops.push(Operation::InsertColumn {
                    entity: *eid,
                    column: col.clone(),
                    after,
                });
                current_order.push(cid);
            }
        }

        // Patch surviving columns whose fields changed.
        for (cid, new_col) in &new_ent.column_data {
            let Some(old_col) = old_ent.column_data.get(cid) else {
                continue;
            };
            let patch = diff_column_patch(old_col, new_col);
            if !patch.is_empty() {
                ops.push(Operation::UpdateColumn {
                    entity: *eid,
                    id: *cid,
                    patch,
                });
            }
        }

        // Reorder columns when the order changed.
        if current_order != new_ent.columns && !new_ent.columns.is_empty() {
            ops.push(Operation::ReorderColumns {
                entity: *eid,
                columns: new_ent.columns.clone(),
            });
        }

        // Upsert added or modified constraints & indexes.
        for (cid, new_con) in &new_ent.constraints {
            if old_ent.constraints.get(cid) != Some(new_con) {
                ops.push(Operation::SetConstraint(ConstraintChange::Set {
                    entity: *eid,
                    constraint: new_con.clone(),
                }));
            }
        }
        for (iid, new_idx) in &new_ent.indexes {
            if old_ent.indexes.get(iid) != Some(new_idx) {
                ops.push(Operation::SetIndex(IndexChange::Set {
                    entity: *eid,
                    index: new_idx.clone(),
                }));
            }
        }
    }

    // 8. Sync custom types.
    for tid in existing.custom_types.keys() {
        if !target.custom_types.contains_key(tid) {
            ops.push(Operation::SetCustomType(TypeChange::Remove(*tid)));
        }
    }
    for (tid, ct) in &target.custom_types {
        if existing.custom_types.get(tid) != Some(ct) {
            ops.push(Operation::SetCustomType(TypeChange::Set(ct.clone())));
        }
    }

    // 9. Create or update relationships.
    for (rid, new_rel) in &target.relationships {
        if !existing.relationships.contains_key(rid) || pre_deleted_rels.contains(rid) {
            ops.push(Operation::CreateRelationship(new_rel.clone()));
        } else if existing.relationships.get(rid) != Some(new_rel) {
            ops.push(Operation::UpdateRelationship(new_rel.clone()));
        }
    }

    // 10. Upsert new/modified areas and notes.
    for (aid, area) in &target.areas {
        if existing.areas.get(aid) != Some(area) || !removed_entities.is_empty() {
            ops.push(Operation::SetArea(AreaChange::Set(area.clone())));
        }
    }
    for (nid, note) in &target.notes {
        if existing.notes.get(nid) != Some(note) {
            ops.push(Operation::SetNote(NoteChange::Set(note.clone())));
        }
    }

    // 11. Remove deleted schemas after their entities are gone.
    for sid in existing.schemas.keys() {
        if !target.schemas.contains_key(sid) {
            ops.push(Operation::SetSchema(SchemaChange::Remove(*sid)));
        }
    }

    // 12. Place newly created entities while keeping every matched entity's
    //     existing layout position untouched.
    if !new_entity_ids.is_empty() {
        let base_x = existing
            .layout
            .positions
            .values()
            .map(|p| p.x.0)
            .max()
            .map_or(0, |mx| mx.saturating_add(4800)); // +300 logical px in 1/16 px units
        let mut moves = Vec::with_capacity(new_entity_ids.len());
        for (idx, eid) in new_entity_ids.into_iter().enumerate() {
            let pos = target
                .layout
                .positions
                .get(&eid)
                .copied()
                .unwrap_or(ModelPoint {
                    x: LogicalPx(base_x.saturating_add(((idx % 3) as i64) * 4000)),
                    y: LogicalPx(((idx / 3) as i64) * 3200),
                });
            moves.push(EntityPosition {
                entity: eid,
                position: pos,
            });
        }
        ops.push(Operation::MoveEntities(moves));
    }

    ops
}

fn diff_column_patch(old: &Column, new: &Column) -> ColumnPatch {
    let mut patch = ColumnPatch::default();
    if old.name != new.name {
        patch.set_fields.push(ColumnField::Name);
        patch.name = Some(new.name.clone());
    }
    if old.ordinal != new.ordinal {
        patch.set_fields.push(ColumnField::Ordinal);
        patch.ordinal = Some(new.ordinal);
    }
    if old.normalized_type != new.normalized_type {
        patch.set_fields.push(ColumnField::NormalizedType);
        patch.normalized_type = Some(new.normalized_type.clone());
    }
    if old.raw_type != new.raw_type {
        patch.set_fields.push(ColumnField::RawType);
        patch.raw_type = Some(new.raw_type.clone());
    }
    if old.length != new.length {
        patch.set_fields.push(ColumnField::Length);
        patch.length = new.length;
    }
    if old.precision != new.precision {
        patch.set_fields.push(ColumnField::Precision);
        patch.precision = new.precision;
    }
    if old.scale != new.scale {
        patch.set_fields.push(ColumnField::Scale);
        patch.scale = new.scale;
    }
    if old.nullable != new.nullable {
        patch.set_fields.push(ColumnField::Nullable);
        patch.nullable = Some(new.nullable);
    }
    if old.default != new.default {
        patch.set_fields.push(ColumnField::Default);
        patch.default = new.default.clone();
    }
    if old.generation != new.generation {
        patch.set_fields.push(ColumnField::Generation);
        patch.generation = new.generation;
    }
    if old.collation != new.collation {
        patch.set_fields.push(ColumnField::Collation);
        patch.collation = new.collation.clone();
    }
    if old.comment != new.comment {
        patch.set_fields.push(ColumnField::Comment);
        patch.comment = new.comment.clone();
    }
    patch
}

/// The dialect the diagram currently speaks (drives export and type hints).
#[must_use]
pub fn current_dialect(session: &DiagramSession) -> Dialect {
    session.optimistic().dialect
}

/// Re-exported so callers spelling out a `DiagramSession::submit` signature
/// (the studio's undo/redo path) name the precondition type from the same
/// seam as the rest of this module.
pub use sqlly_diagram_client::engine_api::Precondition as StagedPrecondition;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_free_name_skips_taken_candidates() {
        assert_eq!(next_free_name("entity", &|_| false), "entity_1");
        assert_eq!(
            next_free_name("entity", &|name| name == "entity_1"),
            "entity_2"
        );
        assert_eq!(
            next_free_name("idx", &|name| name == "idx_1" || name == "idx_2"),
            "idx_3",
        );
    }

    #[test]
    fn fresh_id_gives_distinct_typed_ids() {
        let a: EntityId = fresh_id();
        let b: EntityId = fresh_id();
        assert_ne!(a, b);
        let c: ColumnId = fresh_id();
        assert_ne!(EntityId::from(c.as_uuid()), a);
    }
}
