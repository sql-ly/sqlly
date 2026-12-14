//! Committed events and the batch-apply result.
//!
//! One accepted batch produces exactly one [`CommittedEvent`] — the room's
//! revision counter increments once per atomic batch — and one
//! [`AppliedBatch`] carrying the new state to install plus the inverse
//! operations that power undo.

use serde::{Deserialize, Serialize};

use sqlly_diagram_model::{ActorId, CommandId, Diagram};

use crate::batch::CommandBatch;
use crate::operation::Operation;

/// One committed event: the permanent record of an accepted batch.
///
/// `operations` are **normalized**: cascade deletions arrive already expanded
/// into explicit removals, so replaying events reproduces state without
/// re-deriving cascades. `state_hash` is the model's canonical hash of the
/// state after this event.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct CommittedEvent {
    /// The room revision after this event. Revisions are contiguous and
    /// start at 1 for the first committed batch (revision 0 is the initial
    /// snapshot).
    pub revision: u64,
    /// The command that produced this event.
    pub command_id: CommandId,
    /// The actor the room attributed the command to.
    pub actor: ActorId,
    /// The normalized operations, in application order.
    pub operations: Vec<Operation>,
    /// Canonical hash of the state after this event.
    pub state_hash: [u8; 32],
}

/// The result of applying one accepted batch: the new revision, the event to
/// log and broadcast, the new state to install, and the inverse operations
/// that undo it.
///
/// Callers install [`diagram`](Self::diagram) as the new state; the reducer
/// itself never mutates the state it was handed.
#[derive(Clone, PartialEq, Debug, Serialize, Deserialize)]
pub struct AppliedBatch {
    /// The revision after this batch (`base_revision + 1` under the head's
    /// base-revision enforcement).
    pub revision: u64,
    /// The committed event; exactly one per atomic batch.
    pub committed: Vec<CommittedEvent>,
    /// Inverse operations, in application order: submitting them as a new
    /// batch walks the state back to what it was before this batch.
    pub inverse: Vec<Operation>,
    /// The new state to install.
    pub diagram: Diagram,
}

impl AppliedBatch {
    /// The single committed event of this batch. Every accepted batch
    /// produces exactly one.
    #[must_use]
    pub fn event(&self) -> &CommittedEvent {
        // Invariant enforced by the reducer; one element by construction.
        self.committed
            .first()
            .expect("an applied batch always carries exactly one committed event")
    }

    /// The canonical state hash after this batch.
    #[must_use]
    pub fn state_hash(&self) -> [u8; 32] {
        self.event().state_hash
    }

    /// The command ID of the batch that produced this result.
    #[must_use]
    pub fn command_id(&self) -> CommandId {
        self.event().command_id
    }

    /// Builds the result from a prepared application, moving owned payloads
    /// without cloning the diagram or operation vectors.
    pub(crate) fn from_prepared(prepared: crate::reducer::Prepared, batch: &CommandBatch) -> Self {
        Self {
            revision: prepared.revision,
            committed: vec![CommittedEvent {
                revision: prepared.revision,
                command_id: batch.command_id,
                actor: batch.actor,
                operations: prepared.normalized,
                state_hash: prepared.state_hash,
            }],
            inverse: prepared.inverse,
            diagram: prepared.diagram,
        }
    }
}
