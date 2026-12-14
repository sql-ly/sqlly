//! `ENGINE ADAPTATION` — the single seam between this crate and the
//! `sqlly-diagram-engine` / wire-conversion surface.
//!
//! The engine landed, so this module is now a pure re-export: the client's
//! code sees `crate::engine_api as engine` and every type/conversion comes
//! from the real crates. If the engine surface drifts, this file is the
//! only place that names it.

pub use sqlly_diagram_engine::{
    AppliedBatch, AppliedOperations, AreaChange, ColumnField, ColumnPatch, CommandBatch,
    CommittedEvent, ConstraintChange, DiagramError, DiagramReducer, EntityField, EntityPatch,
    EntityPosition, ExtensionChange, FieldVersions, IndexChange, NoteChange, ObjectId, Operation,
    Precondition, PresentationChange, Reducer, SchemaChange, SourceChange, TypeChange,
    VersionTable, apply_operations, apply_operations_only, apply_operations_with_inverse,
    current_field_value, fields, operation_objects,
};
pub use sqlly_diagram_protocol::convert::engine::{
    command_batch_from_wire, command_batch_to_wire, committed_batch_from_wire,
    committed_batch_to_wire, diagnostic_to_wire, operation_from_wire, operation_to_wire,
    precondition_from_wire, precondition_to_wire, rejection_from_error, subject_from_wire,
    subject_to_wire,
};
