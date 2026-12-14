//! The pending-command queue: optimistic intents awaiting server verdicts.
//!
//! Lifecycle (Spec §6): a submitted batch sits `InFlight`; the ACK marks it
//! `Acked` (the ACK alone never advances confirmed state); the committed
//! event removes it. A rejection removes it and rebuilds the optimistic
//! overlay. A resync demotes every entry to `NeedsRebase` — the intent is
//! retained but no longer predicted; an explicit retry re-bases it on the
//! fresh confirmed revision and re-activates it.

use sqlly_diagram_model::CommandId;

use crate::engine_api::CommandBatch;

/// Where a pending batch stands.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub enum PendingStatus {
    /// Sent, no ACK yet.
    InFlight,
    /// ACKed; the committed event (or a resync) will resolve it.
    Acked,
    /// Kept through a resync; prediction suspended until an explicit retry.
    NeedsRebase,
}

/// One optimistic intent.
#[derive(Clone, Debug)]
pub struct PendingCommand {
    /// The engine batch (canonical operations + base revision at submit).
    pub batch: CommandBatch,
    /// When the client last (re)queued it.
    pub submitted_at_ms: u64,
    /// How many times the transport layer sent it (reconnect retries).
    pub sends: u32,
    /// Current status.
    pub status: PendingStatus,
}

/// FIFO of optimistic intents, in submission order.
#[derive(Debug, Default)]
pub struct PendingQueue {
    entries: Vec<PendingCommand>,
}

impl PendingQueue {
    /// Enqueue a new in-flight intent.
    pub fn push_new(&mut self, batch: CommandBatch, now_ms: u64) {
        self.entries.push(PendingCommand {
            batch,
            submitted_at_ms: now_ms,
            sends: 1,
            status: PendingStatus::InFlight,
        });
    }

    /// The queue in submission order.
    #[must_use]
    pub fn entries(&self) -> &[PendingCommand] {
        &self.entries
    }

    /// Batches currently predicted into the optimistic overlay
    /// (`InFlight` + `Acked`, in order).
    pub fn predicted(&self) -> impl Iterator<Item = &PendingCommand> {
        self.entries
            .iter()
            .filter(|entry| matches!(entry.status, PendingStatus::InFlight | PendingStatus::Acked))
    }

    /// Lookup by command id.
    #[must_use]
    pub fn find(&self, command_id: CommandId) -> Option<&PendingCommand> {
        self.entries
            .iter()
            .find(|entry| entry.batch.command_id == command_id)
    }

    /// Mutable lookup by command id.
    pub fn find_mut(&mut self, command_id: CommandId) -> Option<&mut PendingCommand> {
        self.entries
            .iter_mut()
            .find(|entry| entry.batch.command_id == command_id)
    }

    /// Mark an intent ACKed.
    pub fn mark_acked(&mut self, command_id: CommandId) -> bool {
        match self.find_mut(command_id) {
            Some(entry) => {
                entry.status = PendingStatus::Acked;
                true
            }
            None => false,
        }
    }

    /// Remove an intent (committed event applied or rejection rolled back).
    pub fn remove(&mut self, command_id: CommandId) -> Option<PendingCommand> {
        let position = self
            .entries
            .iter()
            .position(|entry| entry.batch.command_id == command_id)?;
        Some(self.entries.remove(position))
    }

    /// Demote every intent to `NeedsRebase` (a resync landed).
    pub fn demote_all(&mut self) {
        for entry in &mut self.entries {
            entry.status = PendingStatus::NeedsRebase;
        }
    }

    /// Re-activate an intent: fresh base revision, one more send.
    /// Returns the updated batch for re-encoding.
    pub fn rebase_and_activate(
        &mut self,
        command_id: CommandId,
        base_revision: u64,
    ) -> Option<CommandBatch> {
        let entry = self
            .entries
            .iter_mut()
            .find(|entry| entry.batch.command_id == command_id)?;
        entry.batch.base_revision = base_revision;
        entry.status = PendingStatus::InFlight;
        entry.sends += 1;
        Some(entry.batch.clone())
    }

    /// Command ids of every intent, in order (for `Resume`).
    pub fn command_ids(&self) -> Vec<CommandId> {
        self.entries
            .iter()
            .map(|entry| entry.batch.command_id)
            .collect()
    }

    /// Number of pending intents.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when nothing is pending.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Drop every intent (session teardown).
    pub fn clear(&mut self) {
        self.entries.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine_api::{CommandBatch, Operation};
    use sqlly_diagram_model::{ActorId, CommandId, DiagramId, EntityId};
    use uuid::Uuid;

    fn batch(command: u128, base: u64) -> CommandBatch {
        CommandBatch {
            diagram_id: DiagramId::new(Uuid::nil()),
            command_id: CommandId::new(Uuid::from_u128(command)),
            actor: ActorId::new(Uuid::nil()),
            base_revision: base,
            operations: vec![Operation::RenameEntity {
                id: EntityId::new(Uuid::nil()),
                name: "x".into(),
            }],
            preconditions: vec![],
        }
    }

    #[test]
    fn lifecycle_push_ack_remove() {
        let mut queue = PendingQueue::default();
        queue.push_new(batch(1, 0), 10);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue.predicted().count(), 1);

        assert!(queue.mark_acked(CommandId::new(Uuid::from_u128(1))));
        assert_eq!(queue.predicted().count(), 1, "acked intents still predict");

        assert!(queue.remove(CommandId::new(Uuid::from_u128(1))).is_some());
        assert!(queue.is_empty());
    }

    #[test]
    fn resync_demotes_and_retry_reactivates() {
        let mut queue = PendingQueue::default();
        queue.push_new(batch(1, 0), 10);
        queue.push_new(batch(2, 0), 10);
        queue.demote_all();
        assert_eq!(
            queue.predicted().count(),
            0,
            "needs-rebase intents stop predicting"
        );

        let rebased = queue.rebase_and_activate(CommandId::new(Uuid::from_u128(2)), 7);
        assert_eq!(rebased.unwrap().base_revision, 7);
        assert_eq!(queue.predicted().count(), 1);
        assert_eq!(queue.command_ids().len(), 2);
    }
}
