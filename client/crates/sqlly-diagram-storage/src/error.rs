//! Storage error type shared by every repository implementation.

use sqlly_diagram_model::ids::{ActorId, CommandId, DiagramId};
use std::path::PathBuf;

/// Errors the repository surface can produce.
///
/// The type is backend-agnostic on purpose: neither the trait nor its
/// memory implementation pulls in `rusqlite`, so callers (and the WASM
/// build) can depend on the repository without the SQLite adapter. Backend
/// failures are reported through [`StorageError::Io`] with the backend's
/// message; constraint hits that carry semantics get their own variants.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StorageError {
    /// Optimistic concurrency: the caller's expected head revision is not
    /// the store's current head. The stalled writer must rebase (`open`,
    /// re-apply, retry) — the store never merges implicitly.
    #[error("head revision conflict: expected {expected}, store is at {actual}")]
    HeadConflict {
        /// Head revision the caller appended against.
        expected: u64,
        /// Head revision the store actually holds.
        actual: u64,
    },

    /// The `(diagram, actor, command)` triple is already recorded. Raised by
    /// the strict `append` path; `receive` treats a full duplicate as an
    /// idempotent success and only errors on a *partial* duplicate.
    #[error("command {command} from actor {actor} is already recorded for diagram {diagram}")]
    DuplicateCommand {
        /// Diagram the command was submitted to.
        diagram: DiagramId,
        /// Actor that submitted it.
        actor: ActorId,
        /// Command id that collided.
        command: CommandId,
    },

    /// A `receive` redelivered a `(actor, command)` that is already recorded,
    /// but not with the request that was recorded: the stored receipt's
    /// `request_hash` differs from the incoming one. Either the command id was
    /// reused for different content or the payload changed on the way, and
    /// both are ambiguous — the store refuses it instead of answering with the
    /// old receipt as though it were a plain duplicate. Nothing was written;
    /// the caller reconciles (resync), it never reapplies blindly.
    #[error(
        "command {command_id} from actor {actor_id} is already recorded with a different request"
    )]
    ReceiptHashMismatch {
        /// Actor that submitted the command.
        actor_id: ActorId,
        /// Command id whose request fingerprint disagrees with its receipt.
        command_id: CommandId,
    },

    /// A `receive` saw part of a batch already recorded. Ambiguous by
    /// definition — the store refuses to guess and never silently reapplies
    /// (Spec §12); the caller forces reconciliation via resync.
    #[error("partially received command batch for diagram {diagram}: {reason}")]
    PartialReceive {
        /// Diagram the batch targeted.
        diagram: DiagramId,
        /// What collided.
        reason: String,
    },

    /// The diagram id has no row. Open-side callers should route through
    /// `create` first; there is no implicit diagram creation.
    #[error("no diagram {diagram} is stored")]
    UnknownDiagram {
        /// The missing diagram.
        diagram: DiagramId,
    },

    /// Stored data failed its integrity or validation checks on open: a
    /// snapshot hash mismatch, an event that does not decode or re-validate,
    /// a revision hole mid-log, or a failed store integrity check.
    /// `backup` names the newest rolling backup of the store, when one
    /// exists — the damaged store is never overwritten on this path.
    #[error("stored diagram {diagram} is corrupt: {reason}")]
    Corrupt {
        /// Diagram whose data is corrupt (all-zero ids for store-level
        /// integrity failures that predate choosing a diagram).
        diagram: DiagramId,
        /// Human-readable failure reason.
        reason: String,
        /// Newest rolling backup of the store, if any.
        backup: Option<PathBuf>,
    },

    /// A request was structurally impossible before any I/O: empty event
    /// list, non-contiguous revisions, receipt/event mismatch, a revision
    /// or timestamp that does not fit the store's i64 columns.
    #[error("{0}")]
    Invalid(String),

    /// View-state (de)serialization failed. The stored bytes are left
    /// untouched; a caller may overwrite them with `save_view_state`.
    #[error("view state is invalid: {0}")]
    ViewState(String),

    /// Backend failure (I/O, SQLite, VACUUM, lock timeouts) with the
    /// backend's message.
    #[error("storage backend failure: {0}")]
    Io(String),
}

/// Convenience alias for storage results.
pub type Result<T> = std::result::Result<T, StorageError>;
