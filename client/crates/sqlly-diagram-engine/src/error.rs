//! The engine's error type: one variant per rejection reason, each with a
//! machine-readable [`DiagramError::code`] for the protocol's rejection
//! mapping.
//!
//! Failed batches leave state untouched; these errors are the *why*. The
//! wire maps the codes onto `sqlly.diagram.v1`'s `ErrorCode` — unknown codes
//! degrade to `Internal`, so new variants stay wire-compatible.

use sqlly_diagram_model::{CommandId, Diagnostic, DiagramId};

use crate::batch::ObjectId;

/// Why a batch was rejected.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum DiagramError {
    /// The batch targets a different diagram than the engine state holds.
    #[error("batch targets diagram {batch_diagram} but the engine state holds {state_diagram}")]
    DiagramMismatch {
        /// The diagram the batch targets.
        batch_diagram: DiagramId,
        /// The diagram the engine state actually holds.
        state_diagram: DiagramId,
    },
    /// The submitter's base revision is stale: the head has moved on.
    #[error("base revision {base_revision} is stale: the head revision is {current_revision}")]
    RevisionConflict {
        /// The revision the batch was based on.
        base_revision: u64,
        /// The head revision at submission time.
        current_revision: u64,
    },
    /// A field-version precondition no longer holds.
    #[error(
        "precondition failed on object {object} field `{field}`: expected version \
         {expected_version}, current version is {current_version}"
    )]
    PreconditionFailed {
        /// The object whose field was pinned.
        object: ObjectId,
        /// The pinned field name.
        field: &'static str,
        /// The version the submitter expected.
        expected_version: u64,
        /// The version the head actually has.
        current_version: u64,
        /// Current value of the conflicting field when the object still exists
        /// (Spec §5.1: reject stale edit with current value). `None` when the
        /// object was deleted or the pin targeted the whole object.
        current_value: Option<String>,
    },
    /// A precondition names a field the engine does not version-track.
    #[error("unknown precondition field `{0}`")]
    UnknownPreconditionField(&'static str),
    /// The command ID is already in the committed history; resubmitting it
    /// would double-apply.
    #[error("command {command_id} is already committed in this diagram's history")]
    DuplicateCommand {
        /// The repeated command ID.
        command_id: CommandId,
    },
    /// The batch carries no operations.
    #[error("the batch carries no operations")]
    EmptyBatch,
    /// An operation payload that could never change anything was submitted
    /// standalone (an empty move list, an all-empty presentation change).
    #[error("{context} carries no changes")]
    EmptyChange {
        /// What the empty payload was.
        context: &'static str,
    },
    /// An operation references an object that does not exist.
    #[error("{object} not found: {context}")]
    NotFound {
        /// The missing object.
        object: ObjectId,
        /// What the operation needed it for.
        context: &'static str,
    },
    /// An operation inserts an object whose ID is already in use.
    #[error("{object} already exists: {context}")]
    AlreadyExists {
        /// The colliding object.
        object: ObjectId,
        /// What the operation tried to insert.
        context: &'static str,
    },
    /// An operation payload is internally inconsistent (a patch mask that
    /// disagrees with its values, a column record missing from its entity's
    /// payload list).
    #[error("invalid operation: {0}")]
    InvalidOperation(String),
    /// An operation this build cannot interpret. The engine's operation enum
    /// is closed, so a decoded-but-uninterpretable operation is the only
    /// source: a protocol or version skew, never ordinary content.
    #[error("unknown or unsupported operation")]
    UnknownOperation,
    /// The batch would commit a state the model validator reports errors on.
    /// The diagnostics are the validator's own findings; warnings do not
    /// reach this variant.
    #[error("validation failed with {} error diagnostics", .0.len())]
    Validation(Vec<Diagnostic>),
    /// Stored history (a snapshot or event log) failed replay integrity
    /// checks.
    #[error("history corrupt at revision {at_revision}: {reason}")]
    CorruptHistory {
        /// The revision the corruption was detected at.
        at_revision: u64,
        /// What failed.
        reason: String,
    },
}

impl DiagramError {
    /// The machine-readable rejection code for the protocol's `Rejection`
    /// mapping. Stable across releases; new codes may be added.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::DiagramMismatch { .. } => "diagram_mismatch",
            Self::RevisionConflict { .. } => "revision_conflict",
            Self::PreconditionFailed { .. } => "precondition_failed",
            Self::UnknownPreconditionField(_) => "unknown_precondition_field",
            Self::DuplicateCommand { .. } => "duplicate_command",
            Self::EmptyBatch => "empty_batch",
            Self::EmptyChange { .. } => "empty_change",
            Self::NotFound { .. } => "not_found",
            Self::AlreadyExists { .. } => "already_exists",
            Self::InvalidOperation(_) => "invalid_operation",
            Self::UnknownOperation => "unknown_operation",
            Self::Validation(_) => "validation_failed",
            Self::CorruptHistory { .. } => "corrupt_history",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::DiagramError;
    use sqlly_diagram_model::Diagnostic;

    #[test]
    fn codes_are_stable_and_distinct() {
        let errors = [
            DiagramError::EmptyBatch,
            DiagramError::UnknownOperation,
            DiagramError::Validation(Vec::<Diagnostic>::new()),
        ];
        let mut codes: Vec<&str> = errors.iter().map(|error| error.code()).collect();
        let unique = codes.len();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), unique, "codes must be distinct");
        assert_eq!(errors[0].code(), "empty_batch");
        assert_eq!(errors[1].code(), "unknown_operation");
        assert_eq!(errors[2].code(), "validation_failed");
    }
}
