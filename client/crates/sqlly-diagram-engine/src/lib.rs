//! `sqlly-diagram-engine` — the deterministic reducer for Diagram Studio.
//!
//! All writes to a diagram document enter through typed [`CommandBatch`]es.
//! The engine validates them against the current state, applies every
//! operation of an accepted batch atomically, stamps the resulting state
//! with the model's canonical hash, and returns the normalized committed
//! operations plus the inverse operations that power undo. It is the
//! server-ordered optimistic-concurrency core described in Spec §5: not a
//! CRDT — concurrent submissions are ordered by whoever owns the head, and
//! stale ones are rejected with precise errors.
//!
//! # Layers
//!
//! * [`reducer::apply_operations`] — the pure kernel: applies a slice of
//!   [`Operation`]s to a working copy, expanding deletion cascades into
//!   explicit removals and recording the inverse of every effect.
//! * [`reducer::DiagramReducer`] / [`reducer::Reducer`] — the CONTRACTS-mandated
//!   pure entry point `fn(&Diagram, &CommandBatch) -> Result<AppliedBatch,
//!   DiagramError>`. No side effects, no RNG, no clock, no threads, no I/O;
//!   the same inputs always produce the same [`AppliedBatch`].
//! * [`head::DocumentHead`] — the stateful owner of the head revision, the
//!   append-only committed event log, and the derived per-object version
//!   counters that field-level preconditions pin. This is what a room or an
//!   embedded host submits batches through.
//!
//! # Concurrency model
//!
//! A batch carries `base_revision` plus optional [`Precondition`]s pinning
//! the expected version of an `(object, field)` pair. [`DocumentHead::submit`]
//! rejects a batch whose base revision is stale
//! ([`DiagramError::RevisionConflict`]) or whose preconditions no longer hold
//! ([`DiagramError::PreconditionFailed`]) before any content is evaluated;
//! the kernel then validates content and invariants. Failed batches leave the
//! head untouched.
//!
//! # Undo/redo
//!
//! Undo and redo are *new command batches*, never a mutation of shared
//! history: an accepted batch returns the inverse operations to resubmit, and
//! redo resubmits the original operations. Both revalidate like any other
//! batch, so undoing a shared change cannot silently overwrite another
//! actor's subsequent work — the inverse batch carries preconditions pinned
//! at the committed result (see [`DocumentHead::preconditions_for`]).
//!
//! # Boundaries
//!
//! No GPUI, no database drivers, no server runtimes, no system clock, no OS
//! RNG, no threads, no filesystem, no networking. IDs and time arrive through
//! command inputs, so the reducer is deterministic and the crate compiles for
//! `wasm32-unknown-unknown`. The only sqlly dependency is
//! `sqlly-diagram-model`.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod batch;
pub mod error;
pub mod event;
pub mod head;
pub mod operation;
pub mod reducer;
pub mod versions;

pub use crate::batch::{CommandBatch, ObjectId, Precondition, fields};
pub use crate::error::DiagramError;
pub use crate::event::{AppliedBatch, CommittedEvent};
pub use crate::head::{DocumentHead, HeadSnapshot};
pub use crate::operation::{
    AreaChange, ColumnField, ColumnPatch, ConstraintChange, EntityField, EntityPatch,
    EntityPosition, ExtensionChange, IndexChange, NoteChange, Operation, PresentationChange,
    SchemaChange, SourceChange, TypeChange,
};
pub use crate::reducer::{
    AppliedOperations, AppliedVersionEffects, DiagramReducer, Reducer, apply_operations,
    apply_operations_only, apply_operations_with_inverse, apply_operations_with_versions,
    operation_objects, validate_errors_for_ops,
};
pub use crate::versions::{FieldVersions, VersionTable, current_field_value};
