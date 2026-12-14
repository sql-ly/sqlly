//! The pure reducer: operation application, cascade expansion, inverse
//! derivation and post-apply validation.
//!
//! Everything in this module is deterministic and side-effect free: no RNG,
//! no clock, no threads, no I/O. The same state and batch always produce the
//! same [`AppliedBatch`], byte for byte.
//!
//! # Application pipeline
//!
//! 1. Shape checks: the batch must be non-empty, target the state's diagram,
//!    and its preconditions must name known fields.
//! 2. The operations apply in order to a working copy
//!    ([`apply_operations`]). Deletion cascades expand eagerly into explicit
//!    removal operations (the model's [`preview_cascade`] computes them), so
//!    the normalized operation list describes every effect and can be
//!    replayed or inverted exactly.
//! 3. The model validator runs on the result; error-severity diagnostics
//!    reject the whole batch ([`DiagramError::Validation`]). Warnings pass
//!    through.
//! 4. The state hash is the model's canonical hash — the engine invents no
//!    second hash.
//! 5. The inverse of every applied operation is collected in reverse order;
//!    submitting it as a new batch walks the state back exactly.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use sqlly_diagram_model::{
    Area, AreaId, CascadeRemoval, Column, ColumnId, Constraint, CustomType, DefaultExpr,
    Diagnostic, Diagram, Entity, EntityId, Index, LogicalPx, NameComparison, Note, NoteAnchor,
    Point, Rect, Relationship, RelationshipId, Schema, canonical_hash, preview_cascade,
    validation::{
        MAX_COMMENT_BYTES, MAX_EXPRESSION_BYTES, MAX_NAME_BYTES, MAX_NOTE_TEXT_BYTES,
        validate_errors,
    },
};

use crate::batch::{CommandBatch, ObjectId, fields};
use crate::error::DiagramError;
use crate::event::{AppliedBatch, CommittedEvent};
use crate::operation::{
    AreaChange, ColumnField, ColumnPatch, ConstraintChange, EntityField, EntityPatch,
    EntityPosition, ExtensionChange, IndexChange, NoteChange as NoteChangeOp, Operation,
    PresentationChange, SchemaChange, SourceChange, TypeChange,
};
use crate::versions::FieldVersions;

/// The version keys one accepted batch touched, deduplicated and sorted.
pub type VersionBumps = Vec<(ObjectId, &'static str)>;

/// What [`apply_operations`] did: the normalized operations (cascades and group
/// moves expanded), one inverse per applied operation, the derived version
/// bumps, and object lifecycle transitions (created vs deleted) for tombstone
/// tracking.
#[derive(Clone, PartialEq, Debug)]
pub struct AppliedOperations {
    /// The operations as they were actually applied — cascades and group moves
    /// expanded into explicit operations. These are what committed events carry.
    pub normalized: Vec<Operation>,
    /// One inverse per applied operation, in application order. Reversing
    /// this list yields the batch's inverse: applying it walks the state
    /// back exactly.
    pub per_operation_inverse: Vec<Operation>,
    /// Every `(object, field)` pair this application touched, deduplicated
    /// and sorted.
    pub bumps: VersionBumps,
    /// Objects created or restored by this application (clears tombstones).
    pub created: Vec<ObjectId>,
    /// Objects deleted by this application (records tombstones).
    pub deleted: Vec<ObjectId>,
}

impl AppliedOperations {
    /// The inverse operations for the whole application, in application
    /// order for the *undo* batch: reverse of the per-operation inverses.
    #[must_use]
    pub fn inverse(&self) -> Vec<Operation> {
        let mut inverse = self.per_operation_inverse.clone();
        inverse.reverse();
        inverse
    }
}

/// Version bumps and lifecycle transitions produced by applying operations
/// without building normalized or inverse operation lists.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct AppliedVersionEffects {
    /// Every `(object, field)` pair touched, deduplicated and sorted.
    pub bumps: VersionBumps,
    /// Objects created or restored (clear tombstones).
    pub created: Vec<ObjectId>,
    /// Objects deleted (record tombstones).
    pub deleted: Vec<ObjectId>,
}

/// The CONTRACTS-mandated reducer surface: a pure function from (state,
/// batch) to an applied result.
///
/// Implementors must not mutate the handed-in state, touch I/O, draw
/// entropy or read a clock. [`Reducer`] is the reference implementation; a
/// room that owns revisions and version counters enforces its concurrency
/// checks *before* delegating here (see [`crate::DocumentHead`]).
pub trait DiagramReducer {
    /// Applies `batch` against `state` and returns the new state plus the
    /// committed event and inverse operations. On error the state is
    /// untouched — the caller keeps its old diagram.
    fn apply(&self, state: &Diagram, batch: &CommandBatch) -> Result<AppliedBatch, DiagramError>;

    /// Optimistic client-side application in place without computing the
    /// canonical SHA-256 hash. On error, `state` is left unchanged.
    ///
    /// Default delegates to [`Self::apply`] so custom reducers remain 100%
    /// backwards-compatible.
    fn apply_optimistic_in_place(
        &self,
        state: &mut Diagram,
        batch: &CommandBatch,
        _trusted_base: bool,
    ) -> Result<(), DiagramError> {
        let applied = self.apply(state, batch)?;
        *state = applied.diagram;
        Ok(())
    }
}

/// The reference [`DiagramReducer`]. Stateless: all knowledge comes from the
/// arguments.
///
/// Without a revision owner the reducer cannot check field-version
/// preconditions or head staleness; it validates the batch's *shape* (known
/// precondition fields) and its *content* (invariants), and derives the new
/// revision as `base_revision + 1`. Production callers submit through
/// [`crate::DocumentHead`], which checks `base_revision` against the head
/// and every field-version precondition before invoking the kernel.
#[derive(Copy, Clone, Default, Debug)]
pub struct Reducer;

impl DiagramReducer for Reducer {
    fn apply(&self, state: &Diagram, batch: &CommandBatch) -> Result<AppliedBatch, DiagramError> {
        let prepared = prepare(state, batch, batch.base_revision)?;
        Ok(AppliedBatch::from_prepared(prepared, batch))
    }

    fn apply_optimistic_in_place(
        &self,
        state: &mut Diagram,
        batch: &CommandBatch,
        trusted_base: bool,
    ) -> Result<(), DiagramError> {
        Reducer::apply_optimistic_in_place(self, state, batch, trusted_base).map(|_| ())
    }
}

impl Reducer {
    /// Applies `batch` against `state`, validating all preconditions (including
    /// delete tombstones and `current_value` conflict reporting) against
    /// `versions`. Returns the [`AppliedBatch`] on success without mutating
    /// `state` or `versions`.
    pub fn apply_with_versions(
        &self,
        state: &Diagram,
        versions: &FieldVersions,
        batch: &CommandBatch,
    ) -> Result<AppliedBatch, DiagramError> {
        if batch.diagram_id != state.id {
            return Err(DiagramError::DiagramMismatch {
                batch_diagram: batch.diagram_id,
                state_diagram: state.id,
            });
        }
        versions.check_batch(state, batch, false)?;
        let prepared = prepare(state, batch, batch.base_revision)?;
        Ok(AppliedBatch::from_prepared(prepared, batch))
    }

    /// Authoritative rebase-aware application shared by [`crate::DocumentHead`]
    /// and external room hosts (Spec §5.1).
    ///
    /// * Rejects `batch.base_revision > current_revision` with
    ///   [`DiagramError::RevisionConflict`].
    /// * Allows automatic rebase when `batch.base_revision < current_revision`
    ///   provided all preconditions hold against `versions`, no tombstoned
    ///   object is resurrected without explicit acknowledgement, and post-apply
    ///   validation succeeds.
    /// * Returns the committed [`AppliedBatch`] (at `current_revision + 1`)
    ///   together with the updated [`FieldVersions`].
    pub fn apply_at_revision(
        &self,
        state: &Diagram,
        current_revision: u64,
        versions: &FieldVersions,
        batch: &CommandBatch,
    ) -> Result<(AppliedBatch, FieldVersions), DiagramError> {
        if batch.diagram_id != state.id {
            return Err(DiagramError::DiagramMismatch {
                batch_diagram: batch.diagram_id,
                state_diagram: state.id,
            });
        }
        if batch.base_revision > current_revision {
            return Err(DiagramError::RevisionConflict {
                base_revision: batch.base_revision,
                current_revision,
            });
        }
        let is_rebased = batch.base_revision < current_revision;
        versions.check_batch(state, batch, is_rebased)?;
        let prepared = prepare(state, batch, current_revision)?;
        let mut next_versions = versions.clone();
        for &(object, field) in &prepared.bumps {
            next_versions.bump(object, field);
        }
        for &object in &prepared.created {
            next_versions.mark_created(object);
        }
        for &object in &prepared.deleted {
            // `bumps` already incremented OBJECT for every deleted object;
            // only record the tombstone without double-bumping.
            next_versions.record_tombstone_only(object);
        }
        let applied = AppliedBatch::from_prepared(prepared, batch);
        Ok((applied, next_versions))
    }

    /// Authoritative rebase-aware application that mutates `state` and
    /// `versions` **in place**, eliminating both full `Diagram::clone()` and
    /// full `FieldVersions::clone()` on the happy path.
    ///
    /// On any operation or validation error, `state` is rolled back via the
    /// collected inverse operations and `versions` is left untouched. When
    /// `trusted_base` is true (the caller guarantees `state` has zero error
    /// diagnostics), fast-set operations use O(k) incremental validation.
    pub fn apply_at_revision_in_place(
        &self,
        state: &mut Diagram,
        versions: &mut FieldVersions,
        current_revision: u64,
        batch: &CommandBatch,
        trusted_base: bool,
    ) -> Result<(CommittedEvent, Vec<Operation>), DiagramError> {
        if batch.diagram_id != state.id {
            return Err(DiagramError::DiagramMismatch {
                batch_diagram: batch.diagram_id,
                state_diagram: state.id,
            });
        }
        if batch.base_revision > current_revision {
            return Err(DiagramError::RevisionConflict {
                base_revision: batch.base_revision,
                current_revision,
            });
        }
        let is_rebased = batch.base_revision < current_revision;
        versions.check_batch(state, batch, is_rebased)?;
        check_batch_shape(state, batch)?;

        let mut normalized = Vec::with_capacity(batch.operations.len());
        let mut per_op_inverse = Vec::with_capacity(batch.operations.len());
        let mut bumps = BTreeSet::new();
        let mut lifecycle = BTreeMap::new();

        for operation in &batch.operations {
            if let Err(err) = apply_one_mode::<true, true, true>(
                state,
                operation,
                &mut normalized,
                &mut per_op_inverse,
                &mut bumps,
                &mut lifecycle,
            ) {
                rollback_inverse(state, &mut per_op_inverse);
                return Err(err);
            }
        }

        let errors = if trusted_base {
            validate_errors_for_ops(state, &batch.operations)
        } else {
            validate_errors(state)
        };
        if !errors.is_empty() {
            rollback_inverse(state, &mut per_op_inverse);
            return Err(DiagramError::Validation(errors));
        }

        let state_hash = canonical_hash(state);
        for (object, field) in bumps {
            versions.bump(object, field);
        }
        for (object, is_live) in lifecycle {
            if is_live {
                versions.mark_created(object);
            } else {
                versions.record_tombstone_only(object);
            }
        }

        per_op_inverse.reverse();
        let event = CommittedEvent {
            revision: current_revision + 1,
            command_id: batch.command_id,
            actor: batch.actor,
            operations: normalized,
            state_hash,
        };
        Ok((event, per_op_inverse))
    }

    /// Optimistic client-side application: validates the batch and returns the
    /// predicted [`Diagram`] without computing the canonical SHA-256 hash.
    pub fn apply_optimistic(
        &self,
        state: &Diagram,
        batch: &CommandBatch,
    ) -> Result<Diagram, DiagramError> {
        check_batch_shape(state, batch)?;
        let mut working = state.clone();
        apply_operations_only(&mut working, &batch.operations)?;
        let errors = validate_errors(&working);
        if !errors.is_empty() {
            return Err(DiagramError::Validation(errors));
        }
        Ok(working)
    }

    /// Optimistic client-side application in place: validates shape, mutates
    /// `state` in place (rolling back via inverse on any failure), runs
    /// incremental validation when `trusted_base` is true, and **skips**
    /// `canonical_hash()` completely. Returns the inverse operations (in undo
    /// order) for the applied batch.
    pub fn apply_optimistic_in_place(
        &self,
        state: &mut Diagram,
        batch: &CommandBatch,
        trusted_base: bool,
    ) -> Result<Vec<Operation>, DiagramError> {
        check_batch_shape(state, batch)?;
        let mut per_op_inverse = Vec::with_capacity(batch.operations.len());
        let mut dummy_norm = Vec::new();
        let mut dummy_bumps = BTreeSet::new();
        let mut dummy_lifecycle = BTreeMap::new();

        for operation in &batch.operations {
            if let Err(err) = apply_one_mode::<false, true, false>(
                state,
                operation,
                &mut dummy_norm,
                &mut per_op_inverse,
                &mut dummy_bumps,
                &mut dummy_lifecycle,
            ) {
                rollback_inverse(state, &mut per_op_inverse);
                return Err(err);
            }
        }

        let errors = if trusted_base {
            validate_errors_for_ops(state, &batch.operations)
        } else {
            validate_errors(state)
        };
        if !errors.is_empty() {
            rollback_inverse(state, &mut per_op_inverse);
            return Err(DiagramError::Validation(errors));
        }

        per_op_inverse.reverse();
        Ok(per_op_inverse)
    }
}

/// Checks non-empty operations, diagram ID match, and known precondition field
/// names.
fn check_batch_shape(state: &Diagram, batch: &CommandBatch) -> Result<(), DiagramError> {
    if batch.operations.is_empty() {
        return Err(DiagramError::EmptyBatch);
    }
    if batch.diagram_id != state.id {
        return Err(DiagramError::DiagramMismatch {
            batch_diagram: batch.diagram_id,
            state_diagram: state.id,
        });
    }
    for precondition in &batch.preconditions {
        if !fields::is_known(precondition.field) {
            return Err(DiagramError::UnknownPreconditionField(precondition.field));
        }
    }
    Ok(())
}

/// Reverses `per_op_inverse` and applies it back to `state` to undo a failed
/// in-place mutation.
fn rollback_inverse(state: &mut Diagram, per_op_inverse: &mut [Operation]) {
    if per_op_inverse.is_empty() {
        return;
    }
    per_op_inverse.reverse();
    let _ = apply_operations_only(state, per_op_inverse);
}

/// Fast-path op-scoped validation for a trusted/known-valid base state.
///
/// When every operation in `operations` belongs to the fast set
/// (`MoveEntities`, `RenameDiagram`, `SetPresentation`, `SetNote`,
/// `RenameEntity`, `UpdateColumn`), validates ONLY the affected objects,
/// coordinates, text bounds, and name scopes in O(k). If any potential error
/// is detected (or any op is outside the fast set), falls back to full
/// `validate_errors(state)` so error codes, messages, subjects, and ordering
/// are 100% identical.
#[must_use]
pub fn validate_errors_for_ops(state: &Diagram, operations: &[Operation]) -> Vec<Diagnostic> {
    for operation in operations {
        match operation {
            Operation::MoveEntities(positions) => {
                for pos in positions {
                    if let Some(pt) = state.layout.positions.get(&pos.entity)
                        && (!pt.x.is_in_range() || !pt.y.is_in_range())
                    {
                        return validate_errors(state);
                    }
                }
            }
            Operation::RenameDiagram(_) => {
                if state.name.len() > MAX_NAME_BYTES {
                    return validate_errors(state);
                }
            }
            Operation::SetPresentation(change) => {
                for entity_id in change.sizes.keys() {
                    if let Some(sz) = state.layout.sizes.get(entity_id)
                        && (!sz.w.is_in_range() || !sz.h.is_in_range() || sz.w.0 < 0 || sz.h.0 < 0)
                    {
                        return validate_errors(state);
                    }
                }
                for rel_id in change.edge_waypoints.keys() {
                    if let Some(pts) = state.layout.edge_waypoints.get(rel_id)
                        && pts
                            .iter()
                            .any(|pt| !pt.x.is_in_range() || !pt.y.is_in_range())
                    {
                        return validate_errors(state);
                    }
                }
            }
            Operation::SetNote(NoteChangeOp::Remove(_)) => {}
            Operation::SetNote(NoteChangeOp::Set(note_op)) => {
                if let Some(note) = state.notes.get(&note_op.id) {
                    if note.id.is_nil() || note.id != note_op.id {
                        return validate_errors(state);
                    }
                    if note.text.len() > MAX_NOTE_TEXT_BYTES {
                        return validate_errors(state);
                    }
                    if !note.rect.origin.x.is_in_range()
                        || !note.rect.origin.y.is_in_range()
                        || !note.rect.size.w.is_in_range()
                        || !note.rect.size.h.is_in_range()
                        || note.rect.size.w.0 < 0
                        || note.rect.size.h.0 < 0
                        || !note.style.font_size.is_in_range()
                        || note.style.font_size.0 <= 0
                    {
                        return validate_errors(state);
                    }
                    match note.anchor {
                        Some(NoteAnchor::Entity(eid)) if !state.entities.contains_key(&eid) => {
                            return validate_errors(state);
                        }
                        Some(NoteAnchor::Column(eid, cid))
                            if !state
                                .entities
                                .get(&eid)
                                .is_some_and(|e| e.column_data.contains_key(&cid)) =>
                        {
                            return validate_errors(state);
                        }
                        _ => {}
                    }
                }
            }
            Operation::RenameEntity { id, .. } => {
                if let Some(entity) = state.entities.get(id) {
                    if entity.name.len() > MAX_NAME_BYTES {
                        return validate_errors(state);
                    }
                    let policy = state
                        .schemas
                        .get(&entity.schema)
                        .map(|s| s.comparison)
                        .unwrap_or_else(|| NameComparison::from_dialect(state.dialect));
                    for (other_id, other) in &state.entities {
                        if other_id != id
                            && other.schema == entity.schema
                            && policy.matches(&other.name, &entity.name)
                        {
                            return validate_errors(state);
                        }
                    }
                }
            }
            Operation::UpdateColumn { entity, id, patch } => {
                if let Some(ent) = state.entities.get(entity)
                    && let Some(col) = ent.column_data.get(id)
                {
                    if col.name.len() > MAX_NAME_BYTES
                        || col.normalized_type.len() > MAX_NAME_BYTES
                        || col.raw_type.len() > MAX_EXPRESSION_BYTES
                        || col
                            .collation
                            .as_deref()
                            .is_some_and(|s| s.len() > MAX_NAME_BYTES)
                        || col.default.as_ref().is_some_and(|d| {
                            let s = match d {
                                DefaultExpr::Literal(s) | DefaultExpr::Expression(s) => s.as_str(),
                            };
                            s.len() > MAX_EXPRESSION_BYTES
                        })
                        || col
                            .comment
                            .as_deref()
                            .is_some_and(|s| s.len() > MAX_COMMENT_BYTES)
                    {
                        return validate_errors(state);
                    }
                    if patch.set_fields.contains(&ColumnField::Name) {
                        let policy = state
                            .schemas
                            .get(&ent.schema)
                            .map(|s| s.comparison)
                            .unwrap_or_else(|| NameComparison::from_dialect(state.dialect));
                        for other_id in &ent.columns {
                            if other_id != id
                                && let Some(other) = ent.column_data.get(other_id)
                                && policy.matches(&other.name, &col.name)
                            {
                                return validate_errors(state);
                            }
                        }
                    }
                }
            }
            _ => return validate_errors(state),
        }
    }
    Vec::new()
}

/// The fully validated result of one batch, before it is packaged as an
/// [`AppliedBatch`].
pub(crate) struct Prepared {
    /// The revision this batch commits (`current_revision + 1`).
    pub revision: u64,
    /// The new state to install.
    pub diagram: Diagram,
    /// Normalized operations (cascades and group moves expanded).
    pub normalized: Vec<Operation>,
    /// Inverse operations in application order for the undo batch.
    pub inverse: Vec<Operation>,
    /// Version bumps for the head's precondition table.
    pub bumps: VersionBumps,
    /// Created/restored object IDs (clear tombstones).
    pub created: Vec<ObjectId>,
    /// Deleted object IDs (add tombstones).
    pub deleted: Vec<ObjectId>,
    /// Canonical hash of the new state.
    pub state_hash: [u8; 32],
}

/// Runs the full kernel over `state`: shape checks, application,
/// post-validation, hashing.
pub(crate) fn prepare(
    state: &Diagram,
    batch: &CommandBatch,
    current_revision: u64,
) -> Result<Prepared, DiagramError> {
    check_batch_shape(state, batch)?;

    let mut working = state.clone();
    let applied = apply_operations(&mut working, &batch.operations)?;

    let errors = validate_errors(&working);
    if !errors.is_empty() {
        return Err(DiagramError::Validation(errors));
    }

    let state_hash = canonical_hash(&working);
    let mut inverse = applied.per_operation_inverse;
    inverse.reverse();
    Ok(Prepared {
        revision: current_revision + 1,
        diagram: working,
        normalized: applied.normalized,
        inverse,
        bumps: applied.bumps,
        created: applied.created,
        deleted: applied.deleted,
        state_hash,
    })
}

/// Applies `operations` in order to `state`, mutating it in place.
///
/// This is the shared kernel both the [`Reducer`] and
/// [`crate::DocumentHead`] build on — and the entry point clients use to
/// apply committed events they received from a room. Every operation is
/// checked against the current working state; the first failure aborts the
/// whole application (partial effects remain in the caller's working copy,
/// which callers must treat as scratch — hand it a clone you can throw away).
pub fn apply_operations(
    state: &mut Diagram,
    operations: &[Operation],
) -> Result<AppliedOperations, DiagramError> {
    let mut normalized = Vec::with_capacity(operations.len());
    let mut inverse = Vec::with_capacity(operations.len());
    let mut bumps = BTreeSet::new();
    let mut lifecycle = BTreeMap::new();

    for operation in operations {
        apply_one_mode::<true, true, true>(
            state,
            operation,
            &mut normalized,
            &mut inverse,
            &mut bumps,
            &mut lifecycle,
        )?;
    }

    let mut created = Vec::new();
    let mut deleted = Vec::new();
    for (object, is_live) in lifecycle {
        if is_live {
            created.push(object);
        } else {
            deleted.push(object);
        }
    }

    Ok(AppliedOperations {
        normalized,
        per_operation_inverse: inverse,
        bumps: bumps.into_iter().collect(),
        created,
        deleted,
    })
}

/// Applies `operations` in order to `state` without recording normalized
/// operations, inverse operations, version bumps, or lifecycle transitions.
///
/// Faster than [`apply_operations`] for callers (such as client commit replay
/// or rollback) that only need the mutated `Diagram`.
pub fn apply_operations_only(
    state: &mut Diagram,
    operations: &[Operation],
) -> Result<(), DiagramError> {
    let mut dummy_norm = Vec::new();
    let mut dummy_inv = Vec::new();
    let mut dummy_bumps = BTreeSet::new();
    let mut dummy_life = BTreeMap::new();
    for operation in operations {
        apply_one_mode::<false, false, false>(
            state,
            operation,
            &mut dummy_norm,
            &mut dummy_inv,
            &mut dummy_bumps,
            &mut dummy_life,
        )?;
    }
    Ok(())
}

/// Applies `operations` in place while tracking only inverse operations so the
/// caller can roll back on a post-apply check (such as a state-hash mismatch).
/// If any operation fails mid-batch, `state` is rolled back automatically.
/// Returns the inverse operations in undo order (already reversed).
pub fn apply_operations_with_inverse(
    state: &mut Diagram,
    operations: &[Operation],
) -> Result<Vec<Operation>, DiagramError> {
    let mut dummy_norm = Vec::new();
    let mut per_op_inverse = Vec::with_capacity(operations.len());
    let mut dummy_bumps = BTreeSet::new();
    let mut dummy_life = BTreeMap::new();
    for operation in operations {
        if let Err(err) = apply_one_mode::<false, true, false>(
            state,
            operation,
            &mut dummy_norm,
            &mut per_op_inverse,
            &mut dummy_bumps,
            &mut dummy_life,
        ) {
            rollback_inverse(state, &mut per_op_inverse);
            return Err(err);
        }
    }
    per_op_inverse.reverse();
    Ok(per_op_inverse)
}

/// Applies `operations` in order to `state`, recording version bumps and
/// lifecycle transitions while skipping normalized and inverse operation lists.
pub fn apply_operations_with_versions(
    state: &mut Diagram,
    operations: &[Operation],
) -> Result<AppliedVersionEffects, DiagramError> {
    let mut dummy_norm = Vec::new();
    let mut dummy_inv = Vec::new();
    let mut bumps = BTreeSet::new();
    let mut lifecycle = BTreeMap::new();
    for operation in operations {
        apply_one_mode::<false, false, true>(
            state,
            operation,
            &mut dummy_norm,
            &mut dummy_inv,
            &mut bumps,
            &mut lifecycle,
        )?;
    }
    let mut created = Vec::new();
    let mut deleted = Vec::new();
    for (object, is_live) in lifecycle {
        if is_live {
            created.push(object);
        } else {
            deleted.push(object);
        }
    }
    Ok(AppliedVersionEffects {
        bumps: bumps.into_iter().collect(),
        created,
        deleted,
    })
}

/// Applies `operations` in place while tracking version effects and inverse
/// operations (skipping normalized operation clones). Rolls back `state` on
/// mid-batch error and returns `(effects, reversed_inverse)`.
pub(crate) fn apply_operations_with_versions_and_inverse(
    state: &mut Diagram,
    operations: &[Operation],
) -> Result<(AppliedVersionEffects, Vec<Operation>), DiagramError> {
    let mut dummy_norm = Vec::new();
    let mut per_op_inverse = Vec::with_capacity(operations.len());
    let mut bumps = BTreeSet::new();
    let mut lifecycle = BTreeMap::new();
    for operation in operations {
        if let Err(err) = apply_one_mode::<false, true, true>(
            state,
            operation,
            &mut dummy_norm,
            &mut per_op_inverse,
            &mut bumps,
            &mut lifecycle,
        ) {
            rollback_inverse(state, &mut per_op_inverse);
            return Err(err);
        }
    }
    let mut created = Vec::new();
    let mut deleted = Vec::new();
    for (object, is_live) in lifecycle {
        if is_live {
            created.push(object);
        } else {
            deleted.push(object);
        }
    }
    per_op_inverse.reverse();
    Ok((
        AppliedVersionEffects {
            bumps: bumps.into_iter().collect(),
            created,
            deleted,
        },
        per_op_inverse,
    ))
}

/// The object ID for any typed model ID.
fn oid(id: impl Into<uuid::Uuid>) -> ObjectId {
    ObjectId::from(id.into())
}

/// Records a version bump (deduplicated by the `BTreeSet`).
fn bump(bumps: &mut BTreeSet<(ObjectId, &'static str)>, object: ObjectId, field: &'static str) {
    bumps.insert((object, field));
}

// ---------------------------------------------------------------------------
// Lookups
// ---------------------------------------------------------------------------

fn require_entity<'a>(
    state: &'a Diagram,
    id: EntityId,
    context: &'static str,
) -> Result<&'a Entity, DiagramError> {
    state.entities.get(&id).ok_or(DiagramError::NotFound {
        object: oid(id),
        context,
    })
}

fn require_relationship<'a>(
    state: &'a Diagram,
    id: RelationshipId,
    context: &'static str,
) -> Result<&'a Relationship, DiagramError> {
    state.relationships.get(&id).ok_or(DiagramError::NotFound {
        object: oid(id),
        context,
    })
}

/// The position of `column` in `entity`'s ordered list, rejecting columns
/// that are not listed (a pre-damaged state the reducer refuses to deepen).
fn require_column_listed(
    state: &Diagram,
    entity: EntityId,
    column: ColumnId,
    context: &'static str,
) -> Result<usize, DiagramError> {
    let listed = require_entity(state, entity, "column owner entity")?
        .columns
        .iter()
        .position(|listed| *listed == column);
    listed.ok_or(DiagramError::NotFound {
        object: oid(column),
        context,
    })
}

// ---------------------------------------------------------------------------
// Payload checks
// ---------------------------------------------------------------------------

/// A new entity's payload must be internally consistent and reference only
/// objects that exist.
fn check_new_entity(state: &Diagram, entity: &Entity) -> Result<(), DiagramError> {
    if state.entities.contains_key(&entity.id) {
        return Err(DiagramError::AlreadyExists {
            object: oid(entity.id),
            context: "entity insert",
        });
    }
    if !state.schemas.contains_key(&entity.schema) {
        return Err(DiagramError::NotFound {
            object: oid(entity.schema),
            context: "entity schema",
        });
    }
    let mut listed = BTreeSet::new();
    for column_id in &entity.columns {
        if !listed.insert(*column_id) {
            return Err(DiagramError::InvalidOperation(format!(
                "entity {} lists column {} twice",
                entity.id, column_id
            )));
        }
        match entity.column_data.get(column_id) {
            None => {
                return Err(DiagramError::InvalidOperation(format!(
                    "entity {} lists column {} without a record for it",
                    entity.id, column_id
                )));
            }
            Some(column) if column.id != *column_id => {
                return Err(DiagramError::InvalidOperation(format!(
                    "column record {} is keyed by {} in the entity payload",
                    column.id, column_id
                )));
            }
            Some(_) => {}
        }
    }
    if entity.column_data.len() != entity.columns.len() {
        return Err(DiagramError::InvalidOperation(format!(
            "entity {} carries {} column records for {} listed columns",
            entity.id,
            entity.column_data.len(),
            entity.columns.len()
        )));
    }
    if !entity.column_data.is_empty() && !state.entities.is_empty() {
        let mut collision: Option<ColumnId> = None;
        if entity.column_data.len() <= 4 {
            for existing in state.entities.values() {
                for &column_id in entity.column_data.keys() {
                    if existing.column_data.contains_key(&column_id)
                        && collision.is_none_or(|prev| column_id < prev)
                    {
                        collision = Some(column_id);
                    }
                }
            }
        } else {
            let new_cols: HashSet<ColumnId> = entity.column_data.keys().copied().collect();
            for existing in state.entities.values() {
                for &column_id in existing.column_data.keys() {
                    if new_cols.contains(&column_id)
                        && collision.is_none_or(|prev| column_id < prev)
                    {
                        collision = Some(column_id);
                    }
                }
            }
        }
        if let Some(column_id) = collision {
            return Err(DiagramError::AlreadyExists {
                object: oid(column_id),
                context: "column insert",
            });
        }
    }
    for (constraint_id, constraint) in &entity.constraints {
        if constraint.id != *constraint_id {
            return Err(DiagramError::InvalidOperation(format!(
                "constraint record {} is keyed by {} in the entity payload",
                constraint.id, constraint_id
            )));
        }
    }
    for (index_id, index) in &entity.indexes {
        if index.id != *index_id {
            return Err(DiagramError::InvalidOperation(format!(
                "index record {} is keyed by {} in the entity payload",
                index.id, index_id
            )));
        }
    }
    Ok(())
}

/// A new column must not collide with any column in the diagram.
fn check_new_column(
    state: &Diagram,
    entity: EntityId,
    column: &Column,
) -> Result<(), DiagramError> {
    if state.find_column(column.id).is_some() {
        return Err(DiagramError::AlreadyExists {
            object: oid(column.id),
            context: "column insert",
        });
    }
    let listed = require_entity(state, entity, "column owner entity")?;
    if listed.columns.contains(&column.id) || listed.column_data.contains_key(&column.id) {
        return Err(DiagramError::AlreadyExists {
            object: oid(column.id),
            context: "column insert",
        });
    }
    Ok(())
}

/// A new relationship's endpoints must exist and its ID must be free.
fn check_new_relationship(
    state: &Diagram,
    relationship: &Relationship,
) -> Result<(), DiagramError> {
    if state.relationships.contains_key(&relationship.id) {
        return Err(DiagramError::AlreadyExists {
            object: oid(relationship.id),
            context: "relationship insert",
        });
    }
    require_entity(state, relationship.source_entity, "relationship source")?;
    require_entity(state, relationship.target_entity, "relationship target")?;
    Ok(())
}

#[inline]
fn column_field_bit(field: ColumnField) -> u16 {
    match field {
        ColumnField::Name => 1 << 0,
        ColumnField::Ordinal => 1 << 1,
        ColumnField::NormalizedType => 1 << 2,
        ColumnField::RawType => 1 << 3,
        ColumnField::Nullable => 1 << 4,
        ColumnField::Length => 1 << 5,
        ColumnField::Precision => 1 << 6,
        ColumnField::Scale => 1 << 7,
        ColumnField::Default => 1 << 8,
        ColumnField::Generation => 1 << 9,
        ColumnField::Collation => 1 << 10,
        ColumnField::Comment => 1 << 11,
    }
}

/// Validates a column patch's mask against its values: no empty mask, no
/// duplicate mask entries, no values without mask entries, and no masked
/// non-optional field without a value.
fn validate_patch(patch: &ColumnPatch) -> Result<(), DiagramError> {
    if patch.is_empty() {
        return Err(DiagramError::EmptyChange {
            context: "UpdateColumn patch",
        });
    }
    let mut mask: u16 = 0;
    for &field in &patch.set_fields {
        let bit = column_field_bit(field);
        if (mask & bit) != 0 {
            return Err(DiagramError::InvalidOperation(format!(
                "column patch masks {field:?} twice"
            )));
        }
        mask |= bit;
    }
    // (field, carried value, optional in the model). Optional model fields
    // may be masked without a value — that means "clear". Non-optional ones
    // must carry one. Values without mask entries are always invalid.
    for (field, carried, optional_in_model) in [
        (ColumnField::Name, patch.name.is_some(), false),
        (ColumnField::Ordinal, patch.ordinal.is_some(), false),
        (
            ColumnField::NormalizedType,
            patch.normalized_type.is_some(),
            false,
        ),
        (ColumnField::RawType, patch.raw_type.is_some(), false),
        (ColumnField::Nullable, patch.nullable.is_some(), false),
        (ColumnField::Length, patch.length.is_some(), true),
        (ColumnField::Precision, patch.precision.is_some(), true),
        (ColumnField::Scale, patch.scale.is_some(), true),
        (ColumnField::Default, patch.default.is_some(), true),
        (ColumnField::Generation, patch.generation.is_some(), true),
        (ColumnField::Collation, patch.collation.is_some(), true),
        (ColumnField::Comment, patch.comment.is_some(), true),
    ] {
        let masked = (mask & column_field_bit(field)) != 0;
        match (masked, carried) {
            (false, true) => {
                return Err(DiagramError::InvalidOperation(format!(
                    "column patch carries a value for {field:?} without masking it"
                )));
            }
            (true, false) if !optional_in_model => {
                return Err(DiagramError::InvalidOperation(format!(
                    "column patch masks {field:?} without carrying a value"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Applies a validated patch to a column record, field by masked field.
fn apply_patch(column: &mut Column, patch: &ColumnPatch) {
    for field in &patch.set_fields {
        match field {
            ColumnField::Name => {
                if let Some(name) = &patch.name {
                    column.name = name.clone();
                }
            }
            ColumnField::Ordinal => {
                if let Some(ordinal) = patch.ordinal {
                    column.ordinal = ordinal;
                }
            }
            ColumnField::NormalizedType => {
                if let Some(normalized_type) = &patch.normalized_type {
                    column.normalized_type = normalized_type.clone();
                }
            }
            ColumnField::RawType => {
                if let Some(raw_type) = &patch.raw_type {
                    column.raw_type = raw_type.clone();
                }
            }
            ColumnField::Length => column.length = patch.length,
            ColumnField::Precision => column.precision = patch.precision,
            ColumnField::Scale => column.scale = patch.scale,
            ColumnField::Nullable => {
                if let Some(nullable) = patch.nullable {
                    column.nullable = nullable;
                }
            }
            ColumnField::Default => column.default = patch.default.clone(),
            ColumnField::Generation => column.generation = patch.generation,
            ColumnField::Collation => column.collation = patch.collation.clone(),
            ColumnField::Comment => column.comment = patch.comment.clone(),
        }
    }
}

/// The inverse patch: the same mask, with every masked field carrying the
/// old value. For optional model fields `None` means "clear", which is
/// exactly right for fields that were absent before the patch; unmasked
/// value slots stay `None` (untouched).
fn inverse_patch(old: &Column, patch: &ColumnPatch) -> ColumnPatch {
    let masked = |field: ColumnField| patch.set_fields.contains(&field);
    ColumnPatch {
        set_fields: patch.set_fields.clone(),
        name: masked(ColumnField::Name).then(|| old.name.clone()),
        ordinal: masked(ColumnField::Ordinal).then_some(old.ordinal),
        normalized_type: masked(ColumnField::NormalizedType).then(|| old.normalized_type.clone()),
        raw_type: masked(ColumnField::RawType).then(|| old.raw_type.clone()),
        length: masked(ColumnField::Length).then_some(old.length).flatten(),
        precision: masked(ColumnField::Precision)
            .then_some(old.precision)
            .flatten(),
        scale: masked(ColumnField::Scale).then_some(old.scale).flatten(),
        nullable: masked(ColumnField::Nullable).then_some(old.nullable),
        default: masked(ColumnField::Default)
            .then(|| old.default.clone())
            .flatten(),
        generation: masked(ColumnField::Generation)
            .then_some(old.generation)
            .flatten(),
        collation: masked(ColumnField::Collation)
            .then(|| old.collation.clone())
            .flatten(),
        comment: masked(ColumnField::Comment)
            .then(|| old.comment.clone())
            .flatten(),
    }
}

/// The precondition fields a patch actually changed, for version bumps.
fn patch_field_bumps(old: &Column, patch: &ColumnPatch) -> Vec<&'static str> {
    let mut bumped = Vec::new();
    for field in &patch.set_fields {
        let changed = match field {
            ColumnField::Name => patch.name.as_deref() != Some(old.name.as_str()),
            ColumnField::Ordinal => patch.ordinal != Some(old.ordinal),
            ColumnField::NormalizedType => {
                patch.normalized_type.as_deref() != Some(old.normalized_type.as_str())
            }
            ColumnField::RawType => patch.raw_type.as_deref() != Some(old.raw_type.as_str()),
            ColumnField::Length => patch.length != old.length,
            ColumnField::Precision => patch.precision != old.precision,
            ColumnField::Scale => patch.scale != old.scale,
            ColumnField::Nullable => patch.nullable != Some(old.nullable),
            ColumnField::Default => patch.default != old.default,
            ColumnField::Generation => patch.generation != old.generation,
            ColumnField::Collation => patch.collation != old.collation,
            ColumnField::Comment => patch.comment != old.comment,
        };
        if changed {
            bumped.push(match field {
                ColumnField::Name => fields::NAME,
                ColumnField::Ordinal => fields::ORDINAL,
                ColumnField::NormalizedType => fields::NORMALIZED_TYPE,
                ColumnField::RawType => fields::RAW_TYPE,
                ColumnField::Length => fields::LENGTH,
                ColumnField::Precision => fields::PRECISION,
                ColumnField::Scale => fields::SCALE,
                ColumnField::Nullable => fields::NULLABLE,
                ColumnField::Default => fields::DEFAULT,
                ColumnField::Generation => fields::GENERATION,
                ColumnField::Collation => fields::COLLATION,
                ColumnField::Comment => fields::COMMENT,
            });
        }
    }
    bumped
}

/// Bumps the relationship fields an updated record actually changed.
fn bump_relationship_fields(
    bumps: &mut BTreeSet<(ObjectId, &'static str)>,
    old: &Relationship,
    new: &Relationship,
) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::SOURCE, old.source_entity != new.source_entity);
    bump_if(fields::TARGET, old.target_entity != new.target_entity);
    bump_if(fields::COLUMN_PAIRS, old.column_pairs != new.column_pairs);
    bump_if(fields::KIND, old.kind != new.kind);
    bump_if(fields::CARDINALITY, old.cardinality != new.cardinality);
    bump_if(fields::ON_DELETE, old.on_delete != new.on_delete);
    bump_if(fields::ON_UPDATE, old.on_update != new.on_update);
    bump_if(fields::PROVENANCE, old.provenance != new.provenance);
    bump_if(
        fields::CONSTRAINT_NAME,
        old.constraint_name != new.constraint_name,
    );
}

/// Bumps the index fields an upserted record actually changed.
fn bump_index_fields(bumps: &mut BTreeSet<(ObjectId, &'static str)>, old: &Index, new: &Index) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::NAME, old.name != new.name);
    bump_if(fields::METHOD, old.method != new.method);
    bump_if(fields::KEYS, old.keys != new.keys);
    bump_if(fields::INCLUDES, old.includes != new.includes);
    bump_if(fields::PREDICATE, old.predicate != new.predicate);
    bump_if(fields::UNIQUE, old.unique != new.unique);
    bump_if(
        fields::VENDOR_PROPERTIES,
        old.vendor_properties != new.vendor_properties,
    );
}

/// Bumps the schema fields an upserted record actually changed.
fn bump_schema_fields(bumps: &mut BTreeSet<(ObjectId, &'static str)>, old: &Schema, new: &Schema) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::NAME, old.name != new.name);
    bump_if(fields::SOURCE, old.source != new.source);
    bump_if(fields::COMMENT, old.comment != new.comment);
    bump_if(fields::COMPARISON, old.comparison != new.comparison);
}

#[inline]
fn entity_field_bit(field: EntityField) -> u16 {
    match field {
        EntityField::Schema => 1 << 0,
        EntityField::Kind => 1 << 1,
        EntityField::Comment => 1 << 2,
        EntityField::Definition => 1 << 3,
        EntityField::SourceIdentity => 1 << 4,
    }
}

/// Validates an entity patch's mask against its values: no empty mask, no
/// duplicate mask entries, no values without mask entries, and no masked
/// non-optional field without a value.
fn validate_entity_patch(patch: &EntityPatch) -> Result<(), DiagramError> {
    if patch.is_empty() {
        return Err(DiagramError::EmptyChange {
            context: "UpdateEntity patch",
        });
    }
    let mut mask: u16 = 0;
    for &field in &patch.set_fields {
        let bit = entity_field_bit(field);
        if (mask & bit) != 0 {
            return Err(DiagramError::InvalidOperation(format!(
                "entity patch masks {field:?} twice"
            )));
        }
        mask |= bit;
    }
    for (field, carried, optional_in_model) in [
        (EntityField::Schema, patch.schema.is_some(), false),
        (EntityField::Kind, patch.kind.is_some(), false),
        (EntityField::Comment, patch.comment.is_some(), true),
        (EntityField::Definition, patch.definition.is_some(), true),
        (
            EntityField::SourceIdentity,
            patch.source_identity.is_some(),
            true,
        ),
    ] {
        let masked = (mask & entity_field_bit(field)) != 0;
        match (masked, carried) {
            (false, true) => {
                return Err(DiagramError::InvalidOperation(format!(
                    "entity patch carries a value for {field:?} without masking it"
                )));
            }
            (true, false) if !optional_in_model => {
                return Err(DiagramError::InvalidOperation(format!(
                    "entity patch masks {field:?} without carrying a value"
                )));
            }
            _ => {}
        }
    }
    Ok(())
}

/// Applies a validated entity patch to an entity record.
fn apply_entity_patch(entity: &mut Entity, patch: &EntityPatch) {
    for field in &patch.set_fields {
        match field {
            EntityField::Schema => {
                if let Some(schema) = patch.schema {
                    entity.schema = schema;
                }
            }
            EntityField::Kind => {
                if let Some(kind) = patch.kind {
                    entity.kind = kind;
                }
            }
            EntityField::Comment => entity.comment = patch.comment.clone(),
            EntityField::Definition => entity.definition = patch.definition.clone(),
            EntityField::SourceIdentity => entity.source_identity = patch.source_identity.clone(),
        }
    }
}

/// Computes the exact inverse patch for an [`EntityPatch`].
fn inverse_entity_patch(old: &Entity, patch: &EntityPatch) -> EntityPatch {
    let masked = |field: EntityField| patch.set_fields.contains(&field);
    EntityPatch {
        set_fields: patch.set_fields.clone(),
        schema: masked(EntityField::Schema).then_some(old.schema),
        kind: masked(EntityField::Kind).then_some(old.kind),
        comment: masked(EntityField::Comment)
            .then(|| old.comment.clone())
            .flatten(),
        definition: masked(EntityField::Definition)
            .then(|| old.definition.clone())
            .flatten(),
        source_identity: masked(EntityField::SourceIdentity)
            .then(|| old.source_identity.clone())
            .flatten(),
    }
}

/// The precondition fields an entity patch actually changed, for version bumps.
fn entity_patch_field_bumps(old: &Entity, patch: &EntityPatch) -> Vec<&'static str> {
    let mut bumped = Vec::new();
    for field in &patch.set_fields {
        let changed = match field {
            EntityField::Schema => patch.schema != Some(old.schema),
            EntityField::Kind => patch.kind != Some(old.kind),
            EntityField::Comment => patch.comment != old.comment,
            EntityField::Definition => patch.definition != old.definition,
            EntityField::SourceIdentity => patch.source_identity != old.source_identity,
        };
        if changed {
            bumped.push(match field {
                EntityField::Schema => fields::SCHEMA,
                EntityField::Kind => fields::KIND,
                EntityField::Comment => fields::COMMENT,
                EntityField::Definition => fields::DEFINITION,
                EntityField::SourceIdentity => fields::SOURCE_IDENTITY,
            });
        }
    }
    bumped
}

/// Bumps the constraint fields an upserted record actually changed.
fn bump_constraint_fields(
    bumps: &mut BTreeSet<(ObjectId, &'static str)>,
    old: &Constraint,
    new: &Constraint,
) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::NAME, old.name != new.name);
    bump_if(fields::KIND, old.kind != new.kind);
    bump_if(fields::COLUMNS, old.columns != new.columns);
    bump_if(fields::EXPRESSION, old.expression != new.expression);
    bump_if(fields::ENFORCEMENT, old.enforcement != new.enforcement);
}

/// Bumps the custom-type fields an upserted record actually changed.
fn bump_type_fields(
    bumps: &mut BTreeSet<(ObjectId, &'static str)>,
    old: &CustomType,
    new: &CustomType,
) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::SCHEMA, old.schema != new.schema);
    bump_if(fields::NAME, old.name != new.name);
    bump_if(fields::KIND, old.kind != new.kind);
    bump_if(fields::DEFINITION, old.definition != new.definition);
    bump_if(fields::DEPENDENCIES, old.dependencies != new.dependencies);
}

/// Bumps the area fields an upserted record actually changed.
fn bump_area_fields(bumps: &mut BTreeSet<(ObjectId, &'static str)>, old: &Area, new: &Area) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::PARENT, old.parent != new.parent);
    bump_if(fields::NAME, old.name != new.name);
    bump_if(fields::COLOR, old.color != new.color);
    bump_if(fields::MEMBERS, old.members != new.members);
    bump_if(fields::RECT, old.rect != new.rect);
    bump_if(fields::COLLAPSED, old.collapsed != new.collapsed);
}

/// Bumps the note fields an upserted record actually changed.
fn bump_note_fields(bumps: &mut BTreeSet<(ObjectId, &'static str)>, old: &Note, new: &Note) {
    let mut bump_if = |field: &'static str, changed: bool| {
        if changed {
            bump(bumps, oid(new.id), field);
        }
    };
    bump_if(fields::TEXT, old.text != new.text);
    bump_if(fields::ANCHOR, old.anchor != new.anchor);
    bump_if(fields::STYLE, old.style != new.style);
    bump_if(fields::RECT, old.rect != new.rect);
}

// ---------------------------------------------------------------------------
// Column removal helpers
// ---------------------------------------------------------------------------

/// Removes a column's record and list entry, returning the record and the
/// column that preceded it in the entity's order (for the inverse's
/// `after` anchor).
fn remove_column_record(
    state: &mut Diagram,
    entity: EntityId,
    column: ColumnId,
) -> Result<(Column, Option<ColumnId>), DiagramError> {
    let target = state
        .entities
        .get_mut(&entity)
        .ok_or(DiagramError::NotFound {
            object: oid(entity),
            context: "column owner entity",
        })?;
    let old = target
        .column_data
        .remove(&column)
        .ok_or(DiagramError::NotFound {
            object: oid(column),
            context: "delete target column",
        })?;
    let predecessor = match target.columns.iter().position(|listed| *listed == column) {
        Some(0) | None => None,
        Some(position) => Some(target.columns[position - 1]),
    };
    target.columns.retain(|listed| *listed != column);
    Ok((old, predecessor))
}

// ---------------------------------------------------------------------------
// Cascade planning
// ---------------------------------------------------------------------------

/// Plans a cascading entity deletion as explicit removal operations:
/// relationships, anchored notes, emptied areas, orphaned foreign keys on
/// surviving entities, membership pruning in surviving areas — everything
/// except the entity record itself, which the caller removes last. The
/// planned operations go through the same [`apply_one`] path as any other
/// operation, so their checks, inverses and version bumps are identical to
/// what a replay of the normalized event recomputes.
fn entity_cascade_ops(state: &Diagram, entity: EntityId) -> Vec<Operation> {
    let preview = preview_cascade(state, &[CascadeRemoval::Entity(entity)]);
    let mut planned = Vec::new();

    for relationship_id in &preview.relationships {
        planned.push(Operation::DeleteRelationship(*relationship_id));
    }
    for note_id in &preview.notes {
        planned.push(Operation::SetNote(NoteChangeOp::Remove(*note_id)));
    }
    // Surviving areas that either lose a member or need reparenting (because
    // their parent area is being emptied) are updated in one combined SetArea
    // per surviving area BEFORE emptied areas are removed.
    let mut updated_areas: BTreeMap<AreaId, Area> = BTreeMap::new();
    for (area_id, area) in &state.areas {
        if preview.areas.binary_search(area_id).is_ok() {
            continue;
        }
        let reparent = preview.reparented_areas.get(area_id);
        let has_member = area.members.contains(&entity);
        if reparent.is_some() || has_member {
            let mut updated = area.clone();
            if let Some(&new_parent) = reparent {
                updated.parent = new_parent;
            }
            if has_member {
                updated.members.retain(|member| *member != entity);
            }
            updated_areas.insert(*area_id, updated);
        }
    }
    for updated in updated_areas.into_values() {
        planned.push(Operation::SetArea(AreaChange::Set(updated)));
    }
    for area_id in &preview.areas {
        planned.push(Operation::SetArea(AreaChange::Remove(*area_id)));
    }
    for (owner, constraint_ids) in &preview.constraints {
        if *owner == entity {
            continue; // The removed entity's own constraints go with it.
        }
        for constraint_id in constraint_ids {
            planned.push(Operation::SetConstraint(ConstraintChange::Remove {
                entity: *owner,
                id: *constraint_id,
            }));
        }
    }
    for (owner, index_ids) in &preview.indexes {
        if *owner == entity {
            continue; // The removed entity's own indexes go with it.
        }
        for index_id in index_ids {
            planned.push(Operation::SetIndex(IndexChange::Remove {
                entity: *owner,
                id: *index_id,
            }));
        }
    }

    planned
}

/// Plans a cascading column deletion: relationships whose pairs referenced
/// the column, notes anchored to it, and the constraints and indexes that
/// lose a member. The column record itself is removed by the caller last.
fn column_cascade_ops(state: &Diagram, entity: EntityId, column: ColumnId) -> Vec<Operation> {
    let preview = preview_cascade(state, &[CascadeRemoval::Column { entity, column }]);
    let mut planned = Vec::new();

    for relationship_id in &preview.relationships {
        planned.push(Operation::DeleteRelationship(*relationship_id));
    }
    for note_id in &preview.notes {
        planned.push(Operation::SetNote(NoteChangeOp::Remove(*note_id)));
    }
    for (owner, constraint_ids) in &preview.constraints {
        for constraint_id in constraint_ids {
            planned.push(Operation::SetConstraint(ConstraintChange::Remove {
                entity: *owner,
                id: *constraint_id,
            }));
        }
    }
    for (owner, index_ids) in &preview.indexes {
        for index_id in index_ids {
            planned.push(Operation::SetIndex(IndexChange::Remove {
                entity: *owner,
                id: *index_id,
            }));
        }
    }

    planned
}

// ---------------------------------------------------------------------------
// One operation
// ---------------------------------------------------------------------------

/// Every object an operation names, deduplicated and sorted — the set whose
/// whole-object versions an undo batch pins before reapplying inverse
/// operations. `RenameDiagram` and `SetPresentation` act on the diagram
/// itself, so callers add the batch's `diagram_id` (as an [`ObjectId`])
/// alongside these.
pub fn operation_objects(operations: &[Operation]) -> Vec<ObjectId> {
    let mut objects = BTreeSet::new();
    for operation in operations {
        collect_objects(operation, &mut objects);
    }
    objects.into_iter().collect()
}

fn collect_objects(operation: &Operation, objects: &mut BTreeSet<ObjectId>) {
    fn insert(objects: &mut BTreeSet<ObjectId>, id: impl Into<uuid::Uuid>) {
        objects.insert(ObjectId::from(id.into()));
    }
    match operation {
        Operation::CreateEntity(entity) => {
            insert(objects, entity.id);
            for column_id in &entity.columns {
                insert(objects, *column_id);
            }
            for constraint_id in entity.constraints.keys() {
                insert(objects, *constraint_id);
            }
            for index_id in entity.indexes.keys() {
                insert(objects, *index_id);
            }
        }
        Operation::RenameEntity { id, .. } | Operation::DeleteEntity { id, .. } => {
            insert(objects, *id)
        }
        Operation::InsertColumn {
            entity,
            column,
            after,
        } => {
            insert(objects, *entity);
            insert(objects, column.id);
            if let Some(after) = after {
                insert(objects, *after);
            }
        }
        Operation::UpdateColumn { entity, id, .. } | Operation::DeleteColumn { entity, id, .. } => {
            insert(objects, *entity);
            insert(objects, *id);
        }
        Operation::MoveEntities(positions) => {
            for position in positions {
                insert(objects, position.entity);
            }
        }
        Operation::CreateRelationship(relationship)
        | Operation::UpdateRelationship(relationship) => {
            insert(objects, relationship.id);
            insert(objects, relationship.source_entity);
            insert(objects, relationship.target_entity);
        }
        Operation::DeleteRelationship(id) => insert(objects, *id),
        Operation::SetIndex(change) => match change {
            IndexChange::Set { entity, index } => {
                insert(objects, *entity);
                insert(objects, index.id);
            }
            IndexChange::Remove { entity, id } => {
                insert(objects, *entity);
                insert(objects, *id);
            }
        },
        Operation::SetConstraint(change) => match change {
            ConstraintChange::Set { entity, constraint } => {
                insert(objects, *entity);
                insert(objects, constraint.id);
            }
            ConstraintChange::Remove { entity, id } => {
                insert(objects, *entity);
                insert(objects, *id);
            }
        },
        Operation::SetCustomType(change) => match change {
            crate::operation::TypeChange::Set(custom_type) => insert(objects, custom_type.id),
            crate::operation::TypeChange::Remove(id) => insert(objects, *id),
        },
        Operation::SetArea(change) => match change {
            AreaChange::Set(area) => {
                insert(objects, area.id);
                for member in &area.members {
                    insert(objects, *member);
                }
            }
            AreaChange::Remove(id) => insert(objects, *id),
        },
        Operation::SetNote(change) => match change {
            NoteChangeOp::Set(note) => {
                insert(objects, note.id);
                match note.anchor {
                    Some(sqlly_diagram_model::NoteAnchor::Entity(entity)) => {
                        insert(objects, entity)
                    }
                    Some(sqlly_diagram_model::NoteAnchor::Column(entity, column)) => {
                        insert(objects, entity);
                        insert(objects, column);
                    }
                    None => {}
                }
            }
            NoteChangeOp::Remove(id) => insert(objects, *id),
        },
        Operation::SetPresentation(change) => {
            for entity in change
                .display_modes
                .keys()
                .chain(change.entity_colors.keys())
                .chain(change.sizes.keys())
                .chain(change.clear_positions.iter())
                .chain(change.clear_sizes.iter())
                .chain(change.clear_display_modes.iter())
                .chain(change.clear_entity_colors.iter())
                .chain(change.z_order.iter())
            {
                insert(objects, *entity);
            }
            for relationship in change
                .edge_waypoints
                .keys()
                .chain(change.clear_edge_waypoints.iter())
            {
                insert(objects, *relationship);
            }
        }
        // Acts on the diagram itself; the caller adds the diagram ID.
        Operation::RenameDiagram(_) | Operation::SetExtension(_) => {}
        Operation::SetSchema(change) => match change {
            SchemaChange::Set(schema) => insert(objects, schema.id),
            SchemaChange::Remove(id) => insert(objects, *id),
        },
        Operation::UpdateEntity { id, .. } => insert(objects, *id),
        Operation::ReorderColumns { entity, columns } => {
            insert(objects, *entity);
            for col in columns {
                insert(objects, *col);
            }
        }
        Operation::MoveArea { id, .. } => insert(objects, *id),
        Operation::SetSource(change) => match change {
            SourceChange::Set { id, .. } | SourceChange::Remove(id) => insert(objects, *id),
        },
    }
}

/// Applies one operation: checks, effect, and (depending on const mode flags)
/// normalized form, inverse, bumps and lifecycle transitions.
#[allow(clippy::too_many_lines)]
fn apply_one_mode<
    const TRACK_NORMALIZED: bool,
    const TRACK_INVERSE: bool,
    const TRACK_VERSIONS: bool,
>(
    state: &mut Diagram,
    operation: &Operation,
    normalized: &mut Vec<Operation>,
    inverse: &mut Vec<Operation>,
    bumps: &mut BTreeSet<(ObjectId, &'static str)>,
    lifecycle: &mut BTreeMap<ObjectId, bool>,
) -> Result<(), DiagramError> {
    match operation {
        Operation::CreateEntity(entity) => {
            check_new_entity(state, entity)?;
            state.entities.insert(entity.id, entity.clone());
            if TRACK_VERSIONS {
                bump(bumps, oid(entity.id), fields::OBJECT);
                lifecycle.insert(oid(entity.id), true);
                for column_id in entity.column_data.keys() {
                    bump(bumps, oid(*column_id), fields::OBJECT);
                    lifecycle.insert(oid(*column_id), true);
                }
                for constraint_id in entity.constraints.keys() {
                    bump(bumps, oid(*constraint_id), fields::OBJECT);
                    lifecycle.insert(oid(*constraint_id), true);
                }
                for index_id in entity.indexes.keys() {
                    bump(bumps, oid(*index_id), fields::OBJECT);
                    lifecycle.insert(oid(*index_id), true);
                }
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::DeleteEntity {
                    id: entity.id,
                    cascade: false,
                });
            }
        }
        Operation::RenameEntity { id, name } => {
            let target = state.entities.get_mut(id).ok_or(DiagramError::NotFound {
                object: oid(*id),
                context: "rename target entity",
            })?;
            let changed = target.name != *name;
            let old_name = if TRACK_INVERSE {
                std::mem::replace(&mut target.name, name.clone())
            } else {
                target.name.clone_from(name);
                String::new()
            };
            if TRACK_VERSIONS {
                bump(bumps, oid(*id), fields::OBJECT);
                if changed {
                    bump(bumps, oid(*id), fields::NAME);
                }
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::RenameEntity {
                    id: *id,
                    name: old_name,
                });
            }
        }
        Operation::DeleteEntity { id, cascade } => {
            if *cascade {
                // The cascade plans explicit removals and reparenting and
                // applies them through this same path, so the committed event
                // (and its replay) carries only explicit, cascade-free
                // operations.
                for sub_operation in entity_cascade_ops(state, *id) {
                    apply_one_mode::<TRACK_NORMALIZED, TRACK_INVERSE, TRACK_VERSIONS>(
                        state,
                        &sub_operation,
                        normalized,
                        inverse,
                        bumps,
                        lifecycle,
                    )?;
                }
            }
            let old_entity = state.entities.remove(id).ok_or(DiagramError::NotFound {
                object: oid(*id),
                context: "delete target entity",
            })?;

            // Clean up all layout entries belonging to the deleted entity so
            // no STALE_LAYOUT_ENTRY warnings remain, and record inverses that
            // restore them AFTER CreateEntity runs during undo.
            let old_pos = state.layout.positions.remove(id);
            let old_size = state.layout.sizes.remove(id);
            let old_mode = state.layout.display_modes.remove(id);
            let old_color = state.layout.entity_colors.remove(id);
            let old_z_order = if state.layout.z_order.contains(id) {
                let prev = if TRACK_INVERSE {
                    Some(state.layout.z_order.clone())
                } else {
                    None
                };
                state.layout.z_order.retain(|e| e != id);
                if TRACK_VERSIONS {
                    bump(bumps, oid(state.id), fields::OBJECT);
                    bump(bumps, oid(state.id), fields::Z_ORDER);
                }
                prev
            } else {
                None
            };

            if TRACK_VERSIONS {
                bump(bumps, oid(*id), fields::OBJECT);
                lifecycle.insert(oid(*id), false);
                for column_id in old_entity.column_data.keys() {
                    bump(bumps, oid(*column_id), fields::OBJECT);
                    lifecycle.insert(oid(*column_id), false);
                }
                for constraint_id in old_entity.constraints.keys() {
                    bump(bumps, oid(*constraint_id), fields::OBJECT);
                    lifecycle.insert(oid(*constraint_id), false);
                }
                for index_id in old_entity.indexes.keys() {
                    bump(bumps, oid(*index_id), fields::OBJECT);
                    lifecycle.insert(oid(*index_id), false);
                }
            }

            if TRACK_NORMALIZED {
                normalized.push(Operation::DeleteEntity {
                    id: *id,
                    cascade: false,
                });
            }

            if TRACK_INVERSE {
                // Note: `AppliedOperations::inverse()` reverses this vec, so push
                // layout restoration FIRST (runs AFTER CreateEntity during undo)
                // and CreateEntity LAST (runs FIRST during undo).
                let mut restore_pres = PresentationChange::default();
                if let Some(size) = old_size {
                    restore_pres.sizes.insert(*id, size);
                }
                if let Some(mode) = old_mode {
                    restore_pres.display_modes.insert(*id, mode);
                }
                if let Some(color) = old_color {
                    restore_pres.entity_colors.insert(*id, color);
                }
                if let Some(z_order) = old_z_order {
                    restore_pres.z_order = z_order;
                }
                if !restore_pres.is_empty() {
                    inverse.push(Operation::SetPresentation(restore_pres));
                }
                if let Some(position) = old_pos {
                    inverse.push(Operation::MoveEntities(vec![EntityPosition {
                        entity: *id,
                        position,
                    }]));
                }
                inverse.push(Operation::CreateEntity(old_entity));
            }
        }
        Operation::InsertColumn {
            entity,
            column,
            after,
        } => {
            check_new_column(state, *entity, column)?;
            let position = match after {
                Some(anchor) => {
                    require_column_listed(state, *entity, *anchor, "insert anchor")? + 1
                }
                // `None` anchors to the front of the list; appending is
                // `after: Some(last_column)`.
                None => 0,
            };
            let owner = state.entities.get_mut(entity).expect("checked above");
            owner.columns.insert(position, column.id);
            owner.column_data.insert(column.id, column.clone());
            if TRACK_VERSIONS {
                bump(bumps, oid(*entity), fields::OBJECT);
                bump(bumps, oid(*entity), fields::COLUMNS);
                bump(bumps, oid(column.id), fields::OBJECT);
                lifecycle.insert(oid(column.id), true);
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::DeleteColumn {
                    entity: *entity,
                    id: column.id,
                    cascade: false,
                });
            }
        }
        Operation::UpdateColumn { entity, id, patch } => {
            validate_patch(patch)?;
            let owner = state
                .entities
                .get_mut(entity)
                .ok_or(DiagramError::NotFound {
                    object: oid(*entity),
                    context: "column owner entity",
                })?;
            let column = owner
                .column_data
                .get_mut(id)
                .ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "patch target column",
                })?;
            if TRACK_VERSIONS {
                bump(bumps, oid(*entity), fields::OBJECT);
                bump(bumps, oid(*id), fields::OBJECT);
                for field in patch_field_bumps(column, patch) {
                    bump(bumps, oid(*id), field);
                }
            }
            let inv_patch = if TRACK_INVERSE {
                Some(inverse_patch(column, patch))
            } else {
                None
            };
            apply_patch(column, patch);
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if let Some(inv_patch) = inv_patch {
                inverse.push(Operation::UpdateColumn {
                    entity: *entity,
                    id: *id,
                    patch: inv_patch,
                });
            }
        }
        Operation::DeleteColumn {
            entity,
            id,
            cascade,
        } => {
            if *cascade {
                for sub_operation in column_cascade_ops(state, *entity, *id) {
                    apply_one_mode::<TRACK_NORMALIZED, TRACK_INVERSE, TRACK_VERSIONS>(
                        state,
                        &sub_operation,
                        normalized,
                        inverse,
                        bumps,
                        lifecycle,
                    )?;
                }
            }
            let (old_column, predecessor) = remove_column_record(state, *entity, *id)?;
            if TRACK_VERSIONS {
                bump(bumps, oid(*entity), fields::OBJECT);
                bump(bumps, oid(*entity), fields::COLUMNS);
                bump(bumps, oid(*id), fields::OBJECT);
                lifecycle.insert(oid(*id), false);
            }
            if TRACK_NORMALIZED {
                normalized.push(Operation::DeleteColumn {
                    entity: *entity,
                    id: *id,
                    cascade: false,
                });
            }
            if TRACK_INVERSE {
                inverse.push(Operation::InsertColumn {
                    entity: *entity,
                    column: old_column,
                    after: predecessor,
                });
            }
        }
        Operation::MoveEntities(positions) => {
            if positions.is_empty() {
                return Err(DiagramError::EmptyChange {
                    context: "MoveEntities",
                });
            }
            // Validate every target entity BEFORE mutating any position so a
            // failure leaves `state` untouched for atomic in-place rollback.
            for position in positions {
                require_entity(state, position.entity, "move target entity")?;
            }
            // Capture each entity's original pre-batch position once so
            // repeated EntityIds within one MoveEntities batch undo cleanly to
            // the pre-batch position (or clear it if previously unset).
            let mut first_seen: BTreeMap<EntityId, Option<Point>> = BTreeMap::new();
            for position in positions {
                let old = state
                    .layout
                    .positions
                    .insert(position.entity, position.position);
                if TRACK_INVERSE {
                    first_seen.entry(position.entity).or_insert(old);
                }
                if TRACK_VERSIONS {
                    bump(bumps, oid(position.entity), fields::OBJECT);
                    if old != Some(position.position) {
                        bump(bumps, oid(position.entity), fields::POSITION);
                    }
                }
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                let mut restore_positions = Vec::new();
                let mut clear_positions = Vec::new();
                for (entity, prior) in first_seen {
                    match prior {
                        Some(position) => {
                            restore_positions.push(EntityPosition { entity, position })
                        }
                        None => clear_positions.push(entity),
                    }
                }
                if !clear_positions.is_empty() {
                    inverse.push(Operation::SetPresentation(PresentationChange {
                        clear_positions,
                        ..PresentationChange::default()
                    }));
                }
                if !restore_positions.is_empty() {
                    inverse.push(Operation::MoveEntities(restore_positions));
                }
            }
        }
        Operation::CreateRelationship(relationship) => {
            check_new_relationship(state, relationship)?;
            state
                .relationships
                .insert(relationship.id, relationship.clone());
            if TRACK_VERSIONS {
                bump(bumps, oid(relationship.id), fields::OBJECT);
                lifecycle.insert(oid(relationship.id), true);
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::DeleteRelationship(relationship.id));
            }
        }
        Operation::UpdateRelationship(relationship) => {
            require_relationship(state, relationship.id, "update target relationship")?;
            require_entity(state, relationship.source_entity, "relationship source")?;
            require_entity(state, relationship.target_entity, "relationship target")?;
            let old = state
                .relationships
                .insert(relationship.id, relationship.clone())
                .expect("checked above");
            if TRACK_VERSIONS {
                bump(bumps, oid(relationship.id), fields::OBJECT);
                bump_relationship_fields(bumps, &old, relationship);
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::UpdateRelationship(old));
            }
        }
        Operation::DeleteRelationship(id) => {
            let old = state
                .relationships
                .remove(id)
                .ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "delete target relationship",
                })?;
            let old_waypoints = state.layout.edge_waypoints.remove(id);
            if TRACK_VERSIONS {
                bump(bumps, oid(*id), fields::OBJECT);
                lifecycle.insert(oid(*id), false);
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                if let Some(waypoints) = old_waypoints {
                    inverse.push(Operation::SetPresentation(PresentationChange {
                        edge_waypoints: [(*id, waypoints)].into_iter().collect(),
                        ..PresentationChange::default()
                    }));
                }
                inverse.push(Operation::CreateRelationship(old));
            }
        }
        Operation::SetIndex(change) => match change {
            IndexChange::Set { entity, index } => {
                let owner = state
                    .entities
                    .get_mut(entity)
                    .ok_or(DiagramError::NotFound {
                        object: oid(*entity),
                        context: "index owner entity",
                    })?;
                let old = owner.indexes.insert(index.id, index.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(*entity), fields::OBJECT);
                    bump(bumps, oid(index.id), fields::OBJECT);
                    if let Some(old) = &old {
                        bump_index_fields(bumps, old, index);
                    } else {
                        lifecycle.insert(oid(index.id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetIndex(IndexChange::Set {
                            entity: *entity,
                            index: old,
                        }),
                        None => Operation::SetIndex(IndexChange::Remove {
                            entity: *entity,
                            id: index.id,
                        }),
                    });
                }
            }
            IndexChange::Remove { entity, id } => {
                let owner = state
                    .entities
                    .get_mut(entity)
                    .ok_or(DiagramError::NotFound {
                        object: oid(*entity),
                        context: "index owner entity",
                    })?;
                let old = owner.indexes.remove(id).ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "remove target index",
                })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*entity), fields::OBJECT);
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetIndex(IndexChange::Set {
                        entity: *entity,
                        index: old,
                    }));
                }
            }
        },
        Operation::SetConstraint(change) => match change {
            ConstraintChange::Set { entity, constraint } => {
                let owner = state
                    .entities
                    .get_mut(entity)
                    .ok_or(DiagramError::NotFound {
                        object: oid(*entity),
                        context: "constraint owner entity",
                    })?;
                let old = owner.constraints.insert(constraint.id, constraint.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(*entity), fields::OBJECT);
                    bump(bumps, oid(constraint.id), fields::OBJECT);
                    if let Some(old) = &old {
                        bump_constraint_fields(bumps, old, constraint);
                    } else {
                        lifecycle.insert(oid(constraint.id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetConstraint(ConstraintChange::Set {
                            entity: *entity,
                            constraint: old,
                        }),
                        None => Operation::SetConstraint(ConstraintChange::Remove {
                            entity: *entity,
                            id: constraint.id,
                        }),
                    });
                }
            }
            ConstraintChange::Remove { entity, id } => {
                let owner = state
                    .entities
                    .get_mut(entity)
                    .ok_or(DiagramError::NotFound {
                        object: oid(*entity),
                        context: "constraint owner entity",
                    })?;
                let old = owner.constraints.remove(id).ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "remove target constraint",
                })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*entity), fields::OBJECT);
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetConstraint(ConstraintChange::Set {
                        entity: *entity,
                        constraint: old,
                    }));
                }
            }
        },
        Operation::SetCustomType(change) => match change {
            TypeChange::Set(custom_type) => {
                let old = state
                    .custom_types
                    .insert(custom_type.id, custom_type.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(custom_type.id), fields::OBJECT);
                    if let Some(old) = &old {
                        bump_type_fields(bumps, old, custom_type);
                    } else {
                        lifecycle.insert(oid(custom_type.id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetCustomType(TypeChange::Set(old)),
                        None => Operation::SetCustomType(TypeChange::Remove(custom_type.id)),
                    });
                }
            }
            TypeChange::Remove(id) => {
                let old = state
                    .custom_types
                    .remove(id)
                    .ok_or(DiagramError::NotFound {
                        object: oid(*id),
                        context: "remove target type",
                    })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetCustomType(TypeChange::Set(old)));
                }
            }
        },
        Operation::SetArea(change) => match change {
            AreaChange::Set(area) => {
                let old = state.areas.insert(area.id, area.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(area.id), fields::OBJECT);
                    if let Some(old) = &old {
                        bump_area_fields(bumps, old, area);
                    } else {
                        lifecycle.insert(oid(area.id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetArea(AreaChange::Set(old)),
                        None => Operation::SetArea(AreaChange::Remove(area.id)),
                    });
                }
            }
            AreaChange::Remove(id) => {
                let old = state.areas.remove(id).ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "remove target area",
                })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetArea(AreaChange::Set(old)));
                }
            }
        },
        Operation::SetNote(change) => match change {
            NoteChangeOp::Set(note) => {
                let old = state.notes.insert(note.id, note.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(note.id), fields::OBJECT);
                    if let Some(old) = &old {
                        bump_note_fields(bumps, old, note);
                    } else {
                        lifecycle.insert(oid(note.id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetNote(NoteChangeOp::Set(old)),
                        None => Operation::SetNote(NoteChangeOp::Remove(note.id)),
                    });
                }
            }
            NoteChangeOp::Remove(id) => {
                let old = state.notes.remove(id).ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "remove target note",
                })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetNote(NoteChangeOp::Set(old)));
                }
            }
        },
        Operation::SetPresentation(change) => {
            apply_presentation_mode::<TRACK_NORMALIZED, TRACK_INVERSE, TRACK_VERSIONS>(
                state, change, normalized, inverse, bumps,
            )?;
        }
        Operation::RenameDiagram(name) => {
            let changed = state.name != *name;
            let old_name = if TRACK_INVERSE {
                std::mem::replace(&mut state.name, name.clone())
            } else {
                state.name.clone_from(name);
                String::new()
            };
            if TRACK_VERSIONS {
                bump(bumps, oid(state.id), fields::OBJECT);
                if changed {
                    bump(bumps, oid(state.id), fields::NAME);
                }
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::RenameDiagram(old_name));
            }
        }
        Operation::SetSchema(change) => match change {
            SchemaChange::Set(schema) => {
                let old = state.schemas.insert(schema.id, schema.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(schema.id), fields::OBJECT);
                    if let Some(old) = &old {
                        bump_schema_fields(bumps, old, schema);
                    } else {
                        lifecycle.insert(oid(schema.id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetSchema(SchemaChange::Set(old)),
                        None => Operation::SetSchema(SchemaChange::Remove(schema.id)),
                    });
                }
            }
            SchemaChange::Remove(id) => {
                let old = state.schemas.remove(id).ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "remove target schema",
                })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetSchema(SchemaChange::Set(old)));
                }
            }
        },
        Operation::UpdateEntity { id, patch } => {
            validate_entity_patch(patch)?;
            if !state.entities.contains_key(id) {
                return Err(DiagramError::NotFound {
                    object: oid(*id),
                    context: "patch target entity",
                });
            }
            if let Some(schema_id) = patch.schema
                && !state.schemas.contains_key(&schema_id)
            {
                return Err(DiagramError::NotFound {
                    object: oid(schema_id),
                    context: "entity target schema",
                });
            }
            let entity = state.entities.get_mut(id).expect("checked above");
            if TRACK_VERSIONS {
                bump(bumps, oid(*id), fields::OBJECT);
                for field in entity_patch_field_bumps(entity, patch) {
                    bump(bumps, oid(*id), field);
                }
            }
            let inv_patch = if TRACK_INVERSE {
                Some(inverse_entity_patch(entity, patch))
            } else {
                None
            };
            apply_entity_patch(entity, patch);
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if let Some(inv_patch) = inv_patch {
                inverse.push(Operation::UpdateEntity {
                    id: *id,
                    patch: inv_patch,
                });
            }
        }
        Operation::ReorderColumns { entity, columns } => {
            let target = require_entity(state, *entity, "reorder columns target entity")?;
            if target.columns.is_empty() && columns.is_empty() {
                return Err(DiagramError::EmptyChange {
                    context: "ReorderColumns",
                });
            }
            if columns.len() != target.columns.len() {
                return Err(DiagramError::InvalidOperation(format!(
                    "ReorderColumns supplied {} columns for entity {} which has {}",
                    columns.len(),
                    entity,
                    target.columns.len()
                )));
            }
            let existing: HashSet<ColumnId> = target.columns.iter().copied().collect();
            let mut seen = HashSet::with_capacity(columns.len());
            for col_id in columns {
                if !existing.contains(col_id) {
                    return Err(DiagramError::NotFound {
                        object: oid(*col_id),
                        context: "reorder column",
                    });
                }
                if !seen.insert(*col_id) {
                    return Err(DiagramError::InvalidOperation(format!(
                        "ReorderColumns lists column {col_id} twice"
                    )));
                }
            }
            let target_mut = state.entities.get_mut(entity).expect("checked above");
            let changed = target_mut.columns != *columns;
            let old_columns = if TRACK_INVERSE {
                std::mem::replace(&mut target_mut.columns, columns.clone())
            } else {
                target_mut.columns.clone_from(columns);
                Vec::new()
            };
            if TRACK_VERSIONS {
                bump(bumps, oid(*entity), fields::OBJECT);
                if changed {
                    bump(bumps, oid(*entity), fields::COLUMNS);
                }
            }
            if TRACK_NORMALIZED {
                normalized.push(operation.clone());
            }
            if TRACK_INVERSE {
                inverse.push(Operation::ReorderColumns {
                    entity: *entity,
                    columns: old_columns,
                });
            }
        }
        Operation::MoveArea { id, dx, dy } => {
            if dx.0 == 0 && dy.0 == 0 {
                return Err(DiagramError::EmptyChange {
                    context: "MoveArea",
                });
            }
            if !dx.is_in_range() || !dy.is_in_range() {
                return Err(DiagramError::InvalidOperation(
                    "MoveArea delta is outside the representable coordinate range".into(),
                ));
            }
            let area = state.areas.get(id).ok_or(DiagramError::NotFound {
                object: oid(*id),
                context: "move target area",
            })?;

            let checked_shift = |pt: Point| -> Result<Point, DiagramError> {
                let x = pt
                    .x
                    .0
                    .checked_add(dx.0)
                    .filter(|&v| LogicalPx::units_in_range(v))
                    .ok_or_else(|| {
                        DiagramError::InvalidOperation(
                            "MoveArea shifted x outside the representable coordinate range".into(),
                        )
                    })?;
                let y = pt
                    .y
                    .0
                    .checked_add(dy.0)
                    .filter(|&v| LogicalPx::units_in_range(v))
                    .ok_or_else(|| {
                        DiagramError::InvalidOperation(
                            "MoveArea shifted y outside the representable coordinate range".into(),
                        )
                    })?;
                Ok(Point::new(LogicalPx(x), LogicalPx(y)))
            };

            let mut moved_area = area.clone();
            moved_area.rect = Rect::new(checked_shift(area.rect.origin)?, area.rect.size);

            // Deduplicate member entities while preserving order; validate all
            // members exist before mutating.
            let mut seen_members = HashSet::with_capacity(moved_area.members.len());
            let mut member_positions = Vec::new();
            for &member in &moved_area.members {
                if !seen_members.insert(member) {
                    continue;
                }
                require_entity(state, member, "area member entity")?;
                let current_pos = state
                    .layout
                    .positions
                    .get(&member)
                    .copied()
                    .unwrap_or(Point::ORIGIN);
                member_positions.push(EntityPosition {
                    entity: member,
                    position: checked_shift(current_pos)?,
                });
            }

            // Expand group move into explicit SetArea + MoveEntities before
            // commit (Spec §5.1).
            apply_one_mode::<TRACK_NORMALIZED, TRACK_INVERSE, TRACK_VERSIONS>(
                state,
                &Operation::SetArea(AreaChange::Set(moved_area)),
                normalized,
                inverse,
                bumps,
                lifecycle,
            )?;
            if !member_positions.is_empty() {
                apply_one_mode::<TRACK_NORMALIZED, TRACK_INVERSE, TRACK_VERSIONS>(
                    state,
                    &Operation::MoveEntities(member_positions),
                    normalized,
                    inverse,
                    bumps,
                    lifecycle,
                )?;
            }
        }
        Operation::SetSource(change) => match change {
            SourceChange::Set { id, source } => {
                let old = state.sources.insert(*id, source.clone());
                if TRACK_VERSIONS {
                    bump(bumps, oid(*id), fields::OBJECT);
                    if old.is_none() {
                        lifecycle.insert(oid(*id), true);
                    }
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetSource(SourceChange::Set {
                            id: *id,
                            source: old,
                        }),
                        None => Operation::SetSource(SourceChange::Remove(*id)),
                    });
                }
            }
            SourceChange::Remove(id) => {
                let old = state.sources.remove(id).ok_or(DiagramError::NotFound {
                    object: oid(*id),
                    context: "remove target source",
                })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(*id), fields::OBJECT);
                    lifecycle.insert(oid(*id), false);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetSource(SourceChange::Set {
                        id: *id,
                        source: old,
                    }));
                }
            }
        },
        Operation::SetExtension(change) => match change {
            ExtensionChange::Set {
                namespace,
                key,
                value,
            } => {
                let old = state
                    .extensions
                    .insert(namespace, key, value.clone())
                    .map_err(|err| DiagramError::InvalidOperation(err.to_string()))?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(state.id), fields::OBJECT);
                    bump(bumps, oid(state.id), fields::EXTENSIONS);
                }
                if TRACK_NORMALIZED {
                    let canonical_val = state
                        .extensions
                        .get(namespace, key)
                        .cloned()
                        .unwrap_or_else(|| value.clone());
                    normalized.push(Operation::SetExtension(ExtensionChange::Set {
                        namespace: namespace.clone(),
                        key: key.clone(),
                        value: canonical_val,
                    }));
                }
                if TRACK_INVERSE {
                    inverse.push(match old {
                        Some(old) => Operation::SetExtension(ExtensionChange::Set {
                            namespace: namespace.clone(),
                            key: key.clone(),
                            value: old,
                        }),
                        None => Operation::SetExtension(ExtensionChange::Remove {
                            namespace: namespace.clone(),
                            key: key.clone(),
                        }),
                    });
                }
            }
            ExtensionChange::Remove { namespace, key } => {
                let old =
                    state
                        .extensions
                        .remove(namespace, key)
                        .ok_or(DiagramError::NotFound {
                            object: oid(state.id),
                            context: "remove target extension",
                        })?;
                if TRACK_VERSIONS {
                    bump(bumps, oid(state.id), fields::OBJECT);
                    bump(bumps, oid(state.id), fields::EXTENSIONS);
                }
                if TRACK_NORMALIZED {
                    normalized.push(operation.clone());
                }
                if TRACK_INVERSE {
                    inverse.push(Operation::SetExtension(ExtensionChange::Set {
                        namespace: namespace.clone(),
                        key: key.clone(),
                        value: old,
                    }));
                }
            }
        },
    }
    Ok(())
}

/// Applies a presentation change: per-entry upserts and clears for sizes,
/// positions (clears), display modes, colors, waypoints and z-order.
fn apply_presentation_mode<
    const TRACK_NORMALIZED: bool,
    const TRACK_INVERSE: bool,
    const TRACK_VERSIONS: bool,
>(
    state: &mut Diagram,
    change: &PresentationChange,
    normalized: &mut Vec<Operation>,
    inverse: &mut Vec<Operation>,
    bumps: &mut BTreeSet<(ObjectId, &'static str)>,
) -> Result<(), DiagramError> {
    if change.is_empty() {
        return Err(DiagramError::EmptyChange {
            context: "SetPresentation",
        });
    }
    if !change.z_order.is_empty() && change.clear_z_order {
        return Err(DiagramError::InvalidOperation(
            "SetPresentation cannot both replace and clear z_order".into(),
        ));
    }
    for entity in &change.clear_sizes {
        if change.sizes.contains_key(entity) {
            return Err(DiagramError::InvalidOperation(format!(
                "SetPresentation cannot both set and clear size for entity {entity}"
            )));
        }
    }
    for entity in &change.clear_display_modes {
        if change.display_modes.contains_key(entity) {
            return Err(DiagramError::InvalidOperation(format!(
                "SetPresentation cannot both set and clear display_mode for entity {entity}"
            )));
        }
    }
    for entity in &change.clear_entity_colors {
        if change.entity_colors.contains_key(entity) {
            return Err(DiagramError::InvalidOperation(format!(
                "SetPresentation cannot both set and clear color for entity {entity}"
            )));
        }
    }
    for relationship in &change.clear_edge_waypoints {
        if change.edge_waypoints.contains_key(relationship) {
            return Err(DiagramError::InvalidOperation(format!(
                "SetPresentation cannot both set and clear edge_waypoints for relationship {relationship}"
            )));
        }
    }

    for entity in change
        .display_modes
        .keys()
        .chain(change.entity_colors.keys())
        .chain(change.sizes.keys())
        .chain(change.clear_positions.iter())
        .chain(change.clear_sizes.iter())
        .chain(change.clear_display_modes.iter())
        .chain(change.clear_entity_colors.iter())
        .chain(change.z_order.iter())
    {
        require_entity(state, *entity, "presentation target entity")?;
    }
    for relationship in change
        .edge_waypoints
        .keys()
        .chain(change.clear_edge_waypoints.iter())
    {
        require_relationship(state, *relationship, "waypoint target relationship")?;
    }

    let mut inv_pres = PresentationChange::default();
    let mut inv_positions = Vec::new();

    // Upserts: if previously present restore old value; if previously absent
    // emit a clear in the inverse so first-time writes undo cleanly!
    for (entity, mode) in &change.display_modes {
        let old = state.layout.display_modes.insert(*entity, *mode);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.as_ref() != Some(mode) {
                bump(bumps, oid(*entity), fields::DISPLAY_MODE);
            }
        }
        if TRACK_INVERSE {
            match old {
                Some(prev) => {
                    inv_pres.display_modes.insert(*entity, prev);
                }
                None => inv_pres.clear_display_modes.push(*entity),
            }
        }
    }
    for (entity, color) in &change.entity_colors {
        let old = state.layout.entity_colors.insert(*entity, *color);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.as_ref() != Some(color) {
                bump(bumps, oid(*entity), fields::COLOR);
            }
        }
        if TRACK_INVERSE {
            match old {
                Some(prev) => {
                    inv_pres.entity_colors.insert(*entity, prev);
                }
                None => inv_pres.clear_entity_colors.push(*entity),
            }
        }
    }
    for (entity, size) in &change.sizes {
        let old = state.layout.sizes.insert(*entity, *size);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.as_ref() != Some(size) {
                bump(bumps, oid(*entity), fields::SIZE);
            }
        }
        if TRACK_INVERSE {
            match old {
                Some(prev) => {
                    inv_pres.sizes.insert(*entity, prev);
                }
                None => inv_pres.clear_sizes.push(*entity),
            }
        }
    }
    for (relationship, waypoints) in &change.edge_waypoints {
        let old = state
            .layout
            .edge_waypoints
            .insert(*relationship, waypoints.clone());
        if TRACK_VERSIONS {
            bump(bumps, oid(*relationship), fields::OBJECT);
            if old.as_ref() != Some(waypoints) {
                bump(bumps, oid(*relationship), fields::WAYPOINTS);
            }
        }
        if TRACK_INVERSE {
            match old {
                Some(prev) => {
                    inv_pres.edge_waypoints.insert(*relationship, prev);
                }
                None => inv_pres.clear_edge_waypoints.push(*relationship),
            }
        }
    }

    // Clears: restore removed values in the inverse.
    for entity in &change.clear_positions {
        let old = state.layout.positions.remove(entity);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.is_some() {
                bump(bumps, oid(*entity), fields::POSITION);
            }
        }
        if TRACK_INVERSE && let Some(prev) = old {
            inv_positions.push(EntityPosition {
                entity: *entity,
                position: prev,
            });
        }
    }
    for entity in &change.clear_sizes {
        let old = state.layout.sizes.remove(entity);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.is_some() {
                bump(bumps, oid(*entity), fields::SIZE);
            }
        }
        if TRACK_INVERSE && let Some(prev) = old {
            inv_pres.sizes.insert(*entity, prev);
        }
    }
    for entity in &change.clear_display_modes {
        let old = state.layout.display_modes.remove(entity);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.is_some() {
                bump(bumps, oid(*entity), fields::DISPLAY_MODE);
            }
        }
        if TRACK_INVERSE && let Some(prev) = old {
            inv_pres.display_modes.insert(*entity, prev);
        }
    }
    for entity in &change.clear_entity_colors {
        let old = state.layout.entity_colors.remove(entity);
        if TRACK_VERSIONS {
            bump(bumps, oid(*entity), fields::OBJECT);
            if old.is_some() {
                bump(bumps, oid(*entity), fields::COLOR);
            }
        }
        if TRACK_INVERSE && let Some(prev) = old {
            inv_pres.entity_colors.insert(*entity, prev);
        }
    }
    for relationship in &change.clear_edge_waypoints {
        let old = state.layout.edge_waypoints.remove(relationship);
        if TRACK_VERSIONS {
            bump(bumps, oid(*relationship), fields::OBJECT);
            if old.is_some() {
                bump(bumps, oid(*relationship), fields::WAYPOINTS);
            }
        }
        if TRACK_INVERSE && let Some(prev) = old {
            inv_pres.edge_waypoints.insert(*relationship, prev);
        }
    }

    if !change.z_order.is_empty() {
        let previous = std::mem::replace(&mut state.layout.z_order, change.z_order.clone());
        if TRACK_VERSIONS {
            bump(bumps, oid(state.id), fields::OBJECT);
            if previous != change.z_order {
                bump(bumps, oid(state.id), fields::Z_ORDER);
            }
        }
        if TRACK_INVERSE {
            if previous.is_empty() {
                inv_pres.clear_z_order = true;
            } else {
                inv_pres.z_order = previous;
            }
        }
    } else if change.clear_z_order {
        let previous = std::mem::take(&mut state.layout.z_order);
        if TRACK_VERSIONS {
            bump(bumps, oid(state.id), fields::OBJECT);
            if !previous.is_empty() {
                bump(bumps, oid(state.id), fields::Z_ORDER);
            }
        }
        if TRACK_INVERSE && !previous.is_empty() {
            inv_pres.z_order = previous;
        }
    }

    if TRACK_NORMALIZED {
        normalized.push(Operation::SetPresentation(change.clone()));
    }
    if TRACK_INVERSE {
        if !inv_positions.is_empty() {
            inverse.push(Operation::MoveEntities(inv_positions));
        }
        if !inv_pres.is_empty() {
            inverse.push(Operation::SetPresentation(inv_pres));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{DiagramError, Reducer};
    use crate::batch::{CommandBatch, ObjectId, Precondition, fields};
    use crate::operation::Operation;
    use crate::reducer::DiagramReducer;
    use sqlly_diagram_model::{ActorId, CommandId, Diagnostic, Diagram, DiagramId, Dialect};

    fn batch(operations: Vec<Operation>) -> CommandBatch {
        CommandBatch {
            diagram_id: DiagramId::from(uuid::Uuid::from_u128(1)),
            command_id: CommandId::from(uuid::Uuid::from_u128(2)),
            actor: ActorId::from(uuid::Uuid::from_u128(3)),
            base_revision: 0,
            operations,
            preconditions: Vec::new(),
        }
    }

    #[test]
    fn empty_batches_are_rejected() {
        let state = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let error = Reducer.apply(&state, &batch(Vec::new())).unwrap_err();
        assert_eq!(error, DiagramError::EmptyBatch);
        assert_eq!(error.code(), "empty_batch");
    }

    #[test]
    fn foreign_diagrams_are_rejected() {
        let state = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let mut foreign = batch(vec![Operation::RenameDiagram("x".into())]);
        foreign.diagram_id = DiagramId::from(uuid::Uuid::from_u128(99));
        let error = Reducer.apply(&state, &foreign).unwrap_err();
        assert_eq!(
            error,
            DiagramError::DiagramMismatch {
                batch_diagram: DiagramId::from(uuid::Uuid::from_u128(99)),
                state_diagram: DiagramId::from(uuid::Uuid::from_u128(1)),
            }
        );
    }

    #[test]
    fn unknown_precondition_fields_are_rejected_before_content() {
        let state = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let mut invalid = batch(vec![Operation::RenameDiagram("x".into())]);
        invalid.preconditions = vec![Precondition {
            object_id: ObjectId::from(uuid::Uuid::from_u128(1)),
            field: "no_such_field",
            expected_version: 1,
        }];
        let error = Reducer.apply(&state, &invalid).unwrap_err();
        assert_eq!(
            error,
            DiagramError::UnknownPreconditionField("no_such_field")
        );
    }

    #[test]
    fn known_precondition_fields_pass_shape_validation() {
        let state = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        let mut valid = batch(vec![Operation::RenameDiagram("renamed".into())]);
        valid.preconditions = vec![Precondition {
            object_id: ObjectId::from(uuid::Uuid::from_u128(1)),
            field: fields::NAME,
            expected_version: 0,
        }];
        // Shape passes; version enforcement is the DocumentHead's job.
        let applied = Reducer.apply(&state, &valid).expect("shape is valid");
        assert_eq!(applied.revision, 1);
        assert_eq!(applied.diagram.name, "renamed");
    }

    #[test]
    fn validation_errors_reject_and_list_diagnostics() {
        let state = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        // An oversized diagram name trips NAME_TOO_LONG, an error-severity
        // model diagnostic.
        let applied = Reducer.apply(
            &state,
            &batch(vec![Operation::RenameDiagram("x".repeat(300))]),
        );
        match applied {
            Err(DiagramError::Validation(diagnostics)) => {
                assert!(
                    diagnostics
                        .iter()
                        .any(|diagnostic: &Diagnostic| diagnostic.code == "name_too_long")
                );
            }
            other => panic!("expected validation failure, got {other:?}"),
        }
    }

    #[test]
    fn fast_path_validation_matches_full_validation_and_rolls_back_on_error() {
        use sqlly_diagram_model::{
            Column, ColumnId, Entity, EntityId, EntityKind, LogicalPx, NameComparison, Note,
            NoteAnchor, NoteId, NoteStyle, Point, Rect, Rgba8, Schema, SchemaId, Size,
        };
        use std::collections::BTreeMap;

        let schema_id = SchemaId::from(uuid::Uuid::from_u128(10));
        let e1_id = EntityId::from(uuid::Uuid::from_u128(20));
        let e2_id = EntityId::from(uuid::Uuid::from_u128(21));
        let c1_id = ColumnId::from(uuid::Uuid::from_u128(30));
        let c2_id = ColumnId::from(uuid::Uuid::from_u128(31));

        let mut base = Diagram::new(
            DiagramId::from(uuid::Uuid::from_u128(1)),
            "d",
            Dialect::Postgres,
        );
        base.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: "public".into(),
                comment: None,
                comparison: NameComparison::CaseInsensitive,
            },
        );
        let mk_col = |id: ColumnId, name: &str, ordinal: u32| Column {
            id,
            name: name.into(),
            ordinal,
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
        let mut cols1 = BTreeMap::new();
        cols1.insert(c1_id, mk_col(c1_id, "id", 0));
        cols1.insert(c2_id, mk_col(c2_id, "name", 1));
        base.entities.insert(
            e1_id,
            Entity {
                id: e1_id,
                schema: schema_id,
                kind: EntityKind::Table,
                name: "users".into(),
                columns: vec![c1_id, c2_id],
                column_data: cols1,
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );
        base.entities.insert(
            e2_id,
            Entity {
                id: e2_id,
                schema: schema_id,
                kind: EntityKind::Table,
                name: "orders".into(),
                columns: vec![],
                column_data: BTreeMap::new(),
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );

        let invalid_batches = vec![
            // Out-of-range MoveEntities
            batch(vec![Operation::MoveEntities(vec![
                crate::operation::EntityPosition {
                    entity: e1_id,
                    position: Point::new(LogicalPx(LogicalPx::MAX_UNITS + 1), LogicalPx(0)),
                },
            ])]),
            // Oversized RenameDiagram
            batch(vec![Operation::RenameDiagram("x".repeat(300))]),
            // Negative size in SetPresentation
            batch(vec![Operation::SetPresentation(
                crate::operation::PresentationChange {
                    sizes: [(e1_id, Size::new(LogicalPx(-16), LogicalPx(16)))]
                        .into_iter()
                        .collect(),
                    ..crate::operation::PresentationChange::default()
                },
            )]),
            // Dangling anchor in SetNote
            batch(vec![Operation::SetNote(crate::operation::NoteChange::Set(
                Note {
                    id: NoteId::from(uuid::Uuid::from_u128(90)),
                    text: "hi".into(),
                    rect: Rect::new(Point::ORIGIN, Size::new(LogicalPx(16), LogicalPx(16))),
                    anchor: Some(NoteAnchor::Entity(EntityId::from(uuid::Uuid::from_u128(
                        999,
                    )))),
                    style: NoteStyle {
                        color: Rgba8::NEUTRAL,
                        font_size: LogicalPx(160),
                    },
                },
            ))]),
            // Duplicate entity name under CaseInsensitive RenameEntity
            batch(vec![Operation::RenameEntity {
                id: e2_id,
                name: "USERS".into(),
            }]),
            // Duplicate column name under CaseInsensitive UpdateColumn
            batch(vec![Operation::UpdateColumn {
                entity: e1_id,
                id: c2_id,
                patch: crate::operation::ColumnPatch {
                    set_fields: vec![crate::operation::ColumnField::Name],
                    name: Some("ID".into()),
                    ..crate::operation::ColumnPatch::default()
                },
            }]),
        ];

        for b in invalid_batches {
            let expected = Reducer.apply(&base, &b).unwrap_err();
            let mut working_opt = base.clone();
            let got_opt = Reducer
                .apply_optimistic_in_place(&mut working_opt, &b, true)
                .unwrap_err();
            assert_eq!(got_opt, expected);
            assert_eq!(working_opt, base, "optimistic in-place must roll back");

            let mut working_auth = base.clone();
            let mut versions = crate::versions::FieldVersions::new();
            let got_auth = Reducer
                .apply_at_revision_in_place(&mut working_auth, &mut versions, 0, &b, true)
                .unwrap_err();
            assert_eq!(got_auth, expected);
            assert_eq!(working_auth, base, "authoritative in-place must roll back");
            assert_eq!(
                versions,
                crate::versions::FieldVersions::new(),
                "versions must stay untouched on error"
            );
        }
    }
}
