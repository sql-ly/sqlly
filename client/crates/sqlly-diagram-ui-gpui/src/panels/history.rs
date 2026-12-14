//! Client-side undo/redo for SQLLY Diagram Studio.
//!
//! Undo and redo are *new command batches*, never a mutation of shared
//! history (the engine's contract): an accepted batch carries the inverse
//! operations to resubmit, and redo resubmits the original operations. The
//! session API has no undo stack — the client submits batches and observes
//! [`ClientEvent`]s — so the UI keeps its own [`UndoHistory`]:
//!
//! * Every editor action goes through [`UndoHistory::record_submitted`] with
//!   the inverse operations the engine's [`Reducer`] computed against the
//!   pre-submit confirmed state.
//! * When the room commits (`ClientEvent::BatchCommitted` with `own: true`),
//!   the entry moves onto the undo stack; a new action clears the redo stack.
//! * `undo()` / `redo()` pop the matching entry and the studio submits its
//!   operations as a normal batch; the commit moves the entry to the other
//!   stack.
//!
//! Remote commits clear the redo stack (redoing onto a changed document
//! would guess), but never touch the undo stack — an undo batch revalidates
//! like any other batch, so undoing a shared change cannot silently
//! overwrite another actor's work; a conflict surfaces as a rejection
//! (`ClientEvent::BatchRejected`), which restores the popped entry.
//!
//! Limitation, documented: without the room's field-version table the client
//! cannot pin whole-object preconditions the way the engine's
//! `DocumentHead::preconditions_for` does. An undo batch that happens to
//! still apply after an interleaved remote change (same-shape operations)
//! commits; the revalidation catches conflicts that would corrupt the model.

use std::collections::BTreeMap;

use sqlly_diagram_client::engine_api::Operation;
use sqlly_diagram_model::{CommandId, EntityId};

/// Maximum number of committed transactions kept on the undo stack (Spec §5.2).
pub const MAX_UNDO_DEPTH: usize = 100;

/// One committed own batch with both directions of its undo pair.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    /// The committed command this entry undoes/redoes.
    pub command_id: CommandId,
    /// The entity the entry's operations primarily act on, when they act on
    /// one (drives inspector refresh after undo).
    pub subject: Option<EntityId>,
    /// Operations for the redo batch (the original submission).
    pub redo_ops: Vec<Operation>,
    /// Operations for the undo batch (the engine's inverses).
    pub undo_ops: Vec<Operation>,
}

/// What an in-flight undo/redo command carries while awaiting its verdict.
#[derive(Clone, Debug, PartialEq)]
enum InFlight {
    /// An undo batch for this entry is awaiting its commit.
    Undo(HistoryEntry),
    /// A redo batch for this entry is awaiting its commit.
    Redo(HistoryEntry),
}

/// The outcome of one committed command, from the undo/redo perspective.
#[derive(Clone, Debug, PartialEq)]
pub enum HistoryEffect {
    /// A new editor action committed: it pushes onto the undo stack and
    /// clears the redo stack.
    Action(HistoryEntry),
    /// An undo command committed: its entry moves to the redo stack.
    Undo(HistoryEntry),
    /// A redo command committed: its entry moves back onto the undo stack.
    Redo(HistoryEntry),
    /// A remote (not own) command committed: the redo stack is cleared.
    RemoteCommit,
    /// The command is not tracked by this history (a selection-only or
    /// foreign command id).
    Untracked,
}

/// The editor's undo/redo bookkeeping. No GPUI, no clock — the studio feeds
/// it submit/commit observations and reads the stacks.
#[derive(Default)]
pub struct UndoHistory {
    /// Own action batches awaiting their verdict: command id → entry.
    in_flight_actions: BTreeMap<CommandId, HistoryEntry>,
    /// Own undo/redo batches awaiting their verdict.
    in_flight_history: BTreeMap<CommandId, InFlight>,
    /// Committed actions, oldest first; the last entry is the one the next
    /// undo reverses.
    undo_stack: Vec<HistoryEntry>,
    /// Undone actions, oldest first; the last entry is the one the next
    /// redo replays.
    redo_stack: Vec<HistoryEntry>,
}

impl UndoHistory {
    /// An empty history.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Record an editor action the studio just submitted: `command_id` is the
    /// id `DiagramSession::submit` returned, `redo_ops` the submitted
    /// operations, `undo_ops` the engine's inverse operations computed
    /// against the pre-submit confirmed state.
    pub fn record_submitted(
        &mut self,
        command_id: CommandId,
        subject: Option<EntityId>,
        redo_ops: Vec<Operation>,
        undo_ops: Vec<Operation>,
    ) {
        self.in_flight_actions.insert(
            command_id,
            HistoryEntry {
                command_id,
                subject,
                redo_ops,
                undo_ops,
            },
        );
    }

    /// Record an undo batch the studio just submitted for `entry`.
    pub fn record_undo_submitted(&mut self, command_id: CommandId, entry: HistoryEntry) {
        self.in_flight_history
            .insert(command_id, InFlight::Undo(entry));
    }

    /// Record a redo batch the studio just submitted: the entry replays its
    /// original operations.
    pub fn record_redo_submitted(&mut self, command_id: CommandId, entry: HistoryEntry) {
        self.in_flight_history
            .insert(command_id, InFlight::Redo(entry));
    }

    /// Observe a committed command. `own` mirrors `ClientEvent::
    /// BatchCommitted.own` — true when this session authored the batch.
    #[must_use]
    pub fn on_committed(&mut self, command_id: CommandId, own: bool) -> HistoryEffect {
        if let Some(entry) = self.in_flight_actions.remove(&command_id) {
            if own {
                self.push_undo_bounded(entry.clone());
                self.redo_stack.clear();
                HistoryEffect::Action(entry)
            } else {
                // A foreign commit with this id is not a thing; treat any
                // non-own commit of a tracked id as a bookkeeping anomaly and
                // drop the intent rather than guess.
                HistoryEffect::Untracked
            }
        } else if let Some(in_flight) = self.in_flight_history.remove(&command_id) {
            match in_flight {
                InFlight::Undo(entry) => {
                    self.redo_stack.push(entry.clone());
                    HistoryEffect::Undo(entry)
                }
                InFlight::Redo(entry) => {
                    self.push_undo_bounded(entry.clone());
                    HistoryEffect::Redo(entry)
                }
            }
        } else if !own {
            // A remote actor's work invalidates redo: replaying our undone
            // operations onto the changed document would overwrite them.
            self.redo_stack.clear();
            HistoryEffect::RemoteCommit
        } else {
            HistoryEffect::Untracked
        }
    }

    /// A submitted batch was rejected (locally or by the room). An in-flight
    /// undo/redo entry returns to the stack it was popped from; a rejected
    /// action was never committed and leaves no trace.
    pub fn on_rejected(&mut self, command_id: CommandId) -> bool {
        if self.in_flight_actions.remove(&command_id).is_some() {
            return false;
        }
        if let Some(in_flight) = self.in_flight_history.remove(&command_id) {
            match in_flight {
                InFlight::Undo(entry) => self.push_undo_bounded(entry),
                InFlight::Redo(entry) => self.redo_stack.push(entry),
            }
            return true;
        }
        false
    }

    /// The entry the next undo reverses, if any.
    #[must_use]
    pub fn peek_undo(&self) -> Option<&HistoryEntry> {
        self.undo_stack.last()
    }

    /// The entry the next redo replays, if any.
    #[must_use]
    pub fn peek_redo(&self) -> Option<&HistoryEntry> {
        self.redo_stack.last()
    }

    /// Pop the entry for an undo batch the studio is about to submit.
    #[must_use]
    pub fn pop_undo(&mut self) -> Option<HistoryEntry> {
        self.undo_stack.pop()
    }

    /// Pop the entry for a redo batch the studio is about to submit.
    #[must_use]
    pub fn pop_redo(&mut self) -> Option<HistoryEntry> {
        self.redo_stack.pop()
    }

    /// Whether an undo batch can be submitted.
    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_stack.is_empty()
    }

    /// Whether a redo batch can be submitted.
    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_stack.is_empty()
    }

    /// Number of committed actions on the undo stack.
    #[must_use]
    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    /// Number of undone actions on the redo stack.
    #[must_use]
    pub fn redo_depth(&self) -> usize {
        self.redo_stack.len()
    }

    /// Push a popped entry back onto the undo stack — the studio's path
    /// when an undo batch is rejected before submission.
    pub fn push_undo_entry(&mut self, entry: HistoryEntry) {
        self.push_undo_bounded(entry);
    }

    /// Push a popped entry back onto the redo stack — the studio's path
    /// when a redo batch is rejected before submission.
    pub fn push_redo_entry(&mut self, entry: HistoryEntry) {
        self.redo_stack.push(entry);
    }

    /// Appends `entry` to the undo stack, evicting the oldest entries beyond
    /// [`MAX_UNDO_DEPTH`].
    fn push_undo_bounded(&mut self, entry: HistoryEntry) {
        self.undo_stack.push(entry);
        if self.undo_stack.len() > MAX_UNDO_DEPTH {
            let excess = self.undo_stack.len() - MAX_UNDO_DEPTH;
            self.undo_stack.drain(0..excess);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_model::CommandId;
    use uuid::Uuid;

    fn cid(n: u128) -> CommandId {
        CommandId::new(Uuid::from_u128(n))
    }

    #[test]
    fn action_commit_pushes_undo_and_clears_redo() {
        let mut history = UndoHistory::new();
        history.record_submitted(cid(1), None, vec![], vec![]);
        let _ = history.on_committed(cid(1), true);
        history.record_submitted(cid(2), None, vec![], vec![]);
        let _ = history.on_committed(cid(2), true);
        assert!(history.can_undo());
        assert_eq!(history.undo_depth(), 2);

        // Undo one, then a fresh action must clear the redo stack.
        let popped = history.pop_undo().expect("entry");
        history.record_undo_submitted(cid(3), popped);
        let _ = history.on_committed(cid(3), true);
        assert!(history.can_redo());

        history.record_submitted(cid(4), None, vec![], vec![]);
        let _ = history.on_committed(cid(4), true);
        assert!(!history.can_redo(), "a new action clears the redo stack");
        assert_eq!(history.undo_depth(), 2);
    }

    #[test]
    fn undo_commit_moves_entry_to_redo_and_redo_moves_it_back() {
        let mut history = UndoHistory::new();
        history.record_submitted(cid(1), None, vec![], vec![]);
        let _ = history.on_committed(cid(1), true);
        let entry = history.pop_undo().expect("entry");
        history.record_undo_submitted(cid(2), entry);
        assert!(!history.can_undo());
        let _ = history.on_committed(cid(2), true);
        assert!(history.can_redo());
        assert!(!history.can_undo());

        let redone = history.pop_redo().expect("entry");
        history.record_redo_submitted(cid(3), redone);
        let _ = history.on_committed(cid(3), true);
        assert!(history.can_undo());
        assert!(!history.can_redo());
    }

    #[test]
    fn remote_commit_clears_only_the_redo_stack() {
        let mut history = UndoHistory::new();
        // Two committed actions; the newest one undone.
        history.record_submitted(cid(1), None, vec![], vec![]);
        let _ = history.on_committed(cid(1), true);
        history.record_submitted(cid(2), None, vec![], vec![]);
        let _ = history.on_committed(cid(2), true);
        let popped = history.pop_undo().expect("entry");
        history.record_undo_submitted(cid(3), popped);
        let _ = history.on_committed(cid(3), true);
        assert!(history.can_redo());

        assert_eq!(
            history.on_committed(cid(99), false),
            HistoryEffect::RemoteCommit
        );
        assert!(!history.can_redo(), "remote work invalidates redo");
        assert!(history.can_undo(), "the older action is still undoable");
    }

    #[test]
    fn rejection_restores_the_popped_entry() {
        let mut history = UndoHistory::new();
        history.record_submitted(cid(1), None, vec![], vec![]);
        let _ = history.on_committed(cid(1), true);
        let entry = history.pop_undo().expect("entry");
        history.record_undo_submitted(cid(2), entry);
        assert!(!history.can_undo());

        assert!(history.on_rejected(cid(2)), "the undo entry comes back");
        assert!(history.can_undo(), "a rejected undo restores the entry");
        assert!(!history.can_redo());

        // A rejected action command leaves no trace.
        history.record_submitted(cid(3), None, vec![], vec![]);
        assert!(!history.on_rejected(cid(3)));
        assert_eq!(history.undo_depth(), 1);
    }

    #[test]
    fn rejection_drops_the_in_flight_action() {
        let mut history = UndoHistory::new();
        history.record_submitted(cid(1), None, vec![], vec![]);
        history.on_rejected(cid(1));
        let _ = history.on_committed(cid(1), true);
        assert_eq!(history.on_committed(cid(1), true), HistoryEffect::Untracked);
        assert!(!history.can_undo());
    }

    #[test]
    fn untracked_foreign_commit_is_ignored() {
        let mut history = UndoHistory::new();
        assert_eq!(
            history.on_committed(cid(42), false),
            HistoryEffect::RemoteCommit
        );
        assert_eq!(
            history.on_committed(cid(42), true),
            HistoryEffect::Untracked
        );
    }

    #[test]
    fn undo_stack_evicts_oldest_past_max_depth() {
        let mut history = UndoHistory::new();
        for i in 1..=(MAX_UNDO_DEPTH as u128 + 5) {
            history.record_submitted(cid(i), None, vec![], vec![]);
            let _ = history.on_committed(cid(i), true);
        }
        assert_eq!(history.undo_depth(), MAX_UNDO_DEPTH);
        assert_eq!(
            history.peek_undo().expect("top").command_id,
            cid(MAX_UNDO_DEPTH as u128 + 5)
        );
        // Drain all entries; the oldest surviving entry must be #6 (1..=5 evicted).
        let mut oldest = None;
        while let Some(entry) = history.pop_undo() {
            oldest = Some(entry.command_id);
        }
        assert_eq!(oldest, Some(cid(6)));
    }
}
