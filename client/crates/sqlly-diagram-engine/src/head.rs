//! The stateful head: revision tracking, the append-only committed event
//! log, and the version counters field-level preconditions pin.
//!
//! [`DocumentHead`] is what a room or an embedded host submits batches
//! through. It owns the concurrency checks the pure [`Reducer`] cannot make
//! (it sees no history): head staleness, duplicate command IDs and
//! field-version preconditions. On success it installs the new state,
//! appends the committed event and bumps the touched version counters —
//! derived state, rebuildable by replaying the log.
//!
//! Snapshot support: [`DocumentHead::snapshot`] captures the head for
//! persistence, and [`DocumentHead::replay`] rebuilds a head from a snapshot
//! plus a contiguous event tail, verifying every revision and state hash on
//! the way.

use std::collections::BTreeSet;

use sqlly_diagram_model::{ActorId, CommandId, Diagram, canonical_hash};

use crate::batch::{CommandBatch, ObjectId, Precondition, fields};
use crate::error::DiagramError;
use crate::event::{AppliedBatch, CommittedEvent};
use crate::reducer::{
    Reducer, apply_operations_only, apply_operations_with_versions,
    apply_operations_with_versions_and_inverse,
};
pub use crate::versions::{FieldVersions, VersionTable};

/// A persistence-ready capture of the head: the state, its revision, its
/// canonical hash, the version table and tombstones (so field-level
/// preconditions and edit-after-delete guards survive snapshot compaction and
/// promised undo keeps working), plus the committed `(actor, command_id)`
/// dedupe set.
#[derive(Clone, PartialEq, Debug)]
pub struct HeadSnapshot {
    /// The head revision this snapshot captures.
    pub revision: u64,
    /// The document state at that revision.
    pub diagram: Diagram,
    /// The canonical hash of `diagram`.
    pub state_hash: [u8; 32],
    /// The version table at that revision.
    pub versions: VersionTable,
    /// Objects deleted (tombstoned) up to this revision.
    pub deleted: BTreeSet<ObjectId>,
    /// Committed `(actor, command_id)` pairs retained for idempotency across
    /// compaction.
    pub committed_commands: BTreeSet<(ActorId, CommandId)>,
}

/// The authoritative head of one diagram: current state, head revision, the
/// append-only committed event log, the derived field-version & tombstone
/// tracker, and the per-`(actor, command_id)` dedupe set.
///
/// Event-log growth is bounded by the *caller*: take a
/// [`snapshot`](Self::snapshot), persist it, then
/// [`compact`](Self::compact) the retained events. The log itself is only
/// ever appended to or front-trimmed at snapshot boundaries; dedupe receipts
/// survive compaction.
#[derive(Clone, PartialEq, Debug)]
pub struct DocumentHead {
    revision: u64,
    diagram: Diagram,
    state_hash: [u8; 32],
    base_validated: bool,
    events: Vec<CommittedEvent>,
    versions: FieldVersions,
    committed_commands: BTreeSet<(ActorId, CommandId)>,
}

impl DocumentHead {
    /// A head at revision 0 over `diagram` (the initial snapshot), with an
    /// empty event log, version tracker and dedupe set.
    #[must_use]
    pub fn new(diagram: Diagram) -> Self {
        let state_hash = canonical_hash(&diagram);
        Self {
            revision: 0,
            diagram,
            state_hash,
            base_validated: false,
            events: Vec::new(),
            versions: FieldVersions::new(),
            committed_commands: BTreeSet::new(),
        }
    }

    /// The head revision. Starts at 0; every accepted batch increments it by
    /// exactly 1.
    #[must_use]
    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The current committed state.
    #[must_use]
    pub fn diagram(&self) -> &Diagram {
        &self.diagram
    }

    /// The canonical hash of the current state (the same hash committed
    /// events carry). Cached and updated on every mutation: O(1).
    #[must_use]
    pub fn state_hash(&self) -> [u8; 32] {
        self.state_hash
    }

    /// The full retained event log, oldest first.
    #[must_use]
    pub fn events(&self) -> &[CommittedEvent] {
        &self.events
    }

    /// The retained events after `revision` (for `GetChanges` paging). Empty
    /// when the log was compacted past that revision — callers then resync
    /// from a snapshot.
    #[must_use]
    pub fn events_after(&self, revision: u64) -> &[CommittedEvent] {
        let start = self
            .events
            .partition_point(|event| event.revision <= revision);
        &self.events[start..]
    }

    /// The current version of an `(object, field)` pair; 0 when untracked.
    #[must_use]
    pub fn version_of(&self, object: ObjectId, field: &'static str) -> u64 {
        self.versions.version_of(object, field)
    }

    /// The raw version table (for tests and persistence adapters).
    #[must_use]
    pub fn versions(&self) -> &VersionTable {
        self.versions.counters()
    }

    /// The full field-version and tombstone tracker.
    #[must_use]
    pub fn field_versions(&self) -> &FieldVersions {
        &self.versions
    }

    /// Preconditions pinning every given object's whole-object version at its
    /// current value — the pins an undo batch carries so it cannot silently
    /// overwrite another actor's later changes (Spec §5.2).
    #[must_use]
    pub fn preconditions_for(&self, objects: &[ObjectId]) -> Vec<Precondition> {
        objects
            .iter()
            .map(|object| Precondition {
                object_id: *object,
                field: fields::OBJECT,
                expected_version: self.version_of(*object, fields::OBJECT),
            })
            .collect()
    }

    /// Submits a batch: enforces idempotency per `(actor, command_id)`,
    /// delegates rebase, precondition, tombstone and invariant checks to
    /// [`Reducer::apply_at_revision`], and on success installs the new state,
    /// appends the committed event and updates versions and dedupe state.
    ///
    /// When `batch.base_revision < self.revision`, the batch rebases
    /// automatically onto the head as long as all preconditions still hold, no
    /// deleted object is resurrected without acknowledgement, and post-apply
    /// validation succeeds (Spec §5.1). `batch.base_revision > self.revision`
    /// is rejected with [`DiagramError::RevisionConflict`].
    ///
    /// On any error the head is exactly as it was.
    pub fn submit(&mut self, batch: &CommandBatch) -> Result<AppliedBatch, DiagramError> {
        if batch.diagram_id != self.diagram.id {
            return Err(DiagramError::DiagramMismatch {
                batch_diagram: batch.diagram_id,
                state_diagram: self.diagram.id,
            });
        }
        if self
            .committed_commands
            .contains(&(batch.actor, batch.command_id))
        {
            return Err(DiagramError::DuplicateCommand {
                command_id: batch.command_id,
            });
        }

        let (event, inverse) = Reducer.apply_at_revision_in_place(
            &mut self.diagram,
            &mut self.versions,
            self.revision,
            batch,
            self.base_validated,
        )?;

        // Commit: update revision, cached hash, dedupe set and log.
        self.revision = event.revision;
        self.state_hash = event.state_hash;
        self.base_validated = true;
        self.committed_commands
            .insert((batch.actor, batch.command_id));
        self.events.push(event.clone());
        Ok(AppliedBatch {
            revision: event.revision,
            committed: vec![event],
            inverse,
            diagram: self.diagram.clone(),
        })
    }

    /// Installs a committed event received from elsewhere (a room this
    /// client follows): verifies the revision is the next one, applies the
    /// event's normalized operations in place and checks the event's state
    /// hash (rolling back via inverse on mismatch).
    pub fn install_committed(&mut self, event: &CommittedEvent) -> Result<(), DiagramError> {
        if event.revision != self.revision + 1 {
            return Err(DiagramError::CorruptHistory {
                at_revision: event.revision,
                reason: format!("expected revision {}, got a gap", self.revision + 1),
            });
        }
        let (effects, inverse) =
            apply_operations_with_versions_and_inverse(&mut self.diagram, &event.operations)?;
        let state_hash = canonical_hash(&self.diagram);
        if state_hash != event.state_hash {
            let _ = apply_operations_only(&mut self.diagram, &inverse);
            return Err(DiagramError::CorruptHistory {
                at_revision: event.revision,
                reason: "state hash mismatch".to_string(),
            });
        }
        self.revision = event.revision;
        self.state_hash = state_hash;
        self.versions
            .record_effects(&effects.bumps, &effects.created, &effects.deleted);
        self.committed_commands
            .insert((event.actor, event.command_id));
        self.events.push(event.clone());
        Ok(())
    }

    /// A persistence-ready capture of this head.
    #[must_use]
    pub fn snapshot(&self) -> HeadSnapshot {
        HeadSnapshot {
            revision: self.revision,
            diagram: self.diagram.clone(),
            state_hash: self.state_hash,
            versions: self.versions.counters().clone(),
            deleted: self.versions.deleted_objects().clone(),
            committed_commands: self.committed_commands.clone(),
        }
    }

    /// Rebuilds a head from a snapshot, verifying its hash.
    ///
    /// # Errors
    /// [`DiagramError::CorruptHistory`] when the snapshot's hash does not
    /// match its state.
    pub fn from_snapshot(snapshot: HeadSnapshot) -> Result<Self, DiagramError> {
        let state_hash = canonical_hash(&snapshot.diagram);
        if state_hash != snapshot.state_hash {
            return Err(DiagramError::CorruptHistory {
                at_revision: snapshot.revision,
                reason: "snapshot hash mismatch".to_string(),
            });
        }
        Ok(Self {
            revision: snapshot.revision,
            diagram: snapshot.diagram,
            state_hash,
            base_validated: false,
            events: Vec::new(),
            versions: FieldVersions::from_parts(snapshot.versions, snapshot.deleted),
            committed_commands: snapshot.committed_commands,
        })
    }

    /// Rebuilds a head from a snapshot plus the contiguous committed events
    /// that follow it, verifying every revision number and state hash. This
    /// is the "reopen offline" path: snapshot + tail must reproduce the head
    /// exactly, and the version table folds forward through the events.
    ///
    /// Mutates the snapshot's diagram directly across the replay loop without
    /// cloning the document.
    ///
    /// # Errors
    /// [`DiagramError::CorruptHistory`] for a bad snapshot hash, a revision
    /// gap, an unappliable event or a state-hash mismatch.
    pub fn replay(
        snapshot: HeadSnapshot,
        events: Vec<CommittedEvent>,
    ) -> Result<Self, DiagramError> {
        let mut head = Self::from_snapshot(snapshot)?;
        let mut expected_revision = head.revision;
        for event in events {
            expected_revision += 1;
            if event.revision != expected_revision {
                return Err(DiagramError::CorruptHistory {
                    at_revision: event.revision,
                    reason: format!("expected revision {expected_revision} next"),
                });
            }
            let effects = apply_operations_with_versions(&mut head.diagram, &event.operations)?;
            let state_hash = canonical_hash(&head.diagram);
            if state_hash != event.state_hash {
                return Err(DiagramError::CorruptHistory {
                    at_revision: event.revision,
                    reason: "state hash mismatch".to_string(),
                });
            }
            head.state_hash = state_hash;
            head.versions
                .record_effects(&effects.bumps, &effects.created, &effects.deleted);
            head.committed_commands
                .insert((event.actor, event.command_id));
            head.events.push(event);
        }
        head.revision = expected_revision;
        Ok(head)
    }

    /// Drops the retained events up to and including `through_revision`.
    /// Call this only after persisting [`snapshot`](Self::snapshot) — the
    /// dropped events are gone. Dedupe receipts survive compaction so retried
    /// commands cannot double-apply. Returns how many events were dropped.
    pub fn compact(&mut self, through_revision: u64) -> usize {
        let keep = self
            .events
            .partition_point(|event| event.revision <= through_revision);
        self.events.drain(..keep).count()
    }
}

#[cfg(test)]
mod tests {
    use super::DocumentHead;
    use crate::batch::{CommandBatch, ObjectId, Precondition, fields};
    use crate::error::DiagramError;
    use crate::operation::Operation;
    use sqlly_diagram_model::{ActorId, CommandId, Diagram, DiagramId, Dialect};

    fn uid(n: u128) -> uuid::Uuid {
        uuid::Uuid::from_u128(n)
    }

    fn diagram() -> Diagram {
        Diagram::new(DiagramId::from(uid(1)), "head", Dialect::Postgres)
    }

    fn batch(base_revision: u64, command: u128, operations: Vec<Operation>) -> CommandBatch {
        CommandBatch {
            diagram_id: DiagramId::from(uid(1)),
            command_id: CommandId::from(uid(command)),
            actor: ActorId::from(uid(3)),
            base_revision,
            operations,
            preconditions: Vec::new(),
        }
    }

    #[test]
    fn submit_advances_revision_log_and_versions() {
        let mut head = DocumentHead::new(diagram());
        assert_eq!(head.revision(), 0);

        let applied = head
            .submit(&batch(
                0,
                10,
                vec![Operation::RenameDiagram("renamed".into())],
            ))
            .expect("applies");
        assert_eq!(applied.revision, 1);
        assert_eq!(head.revision(), 1);
        assert_eq!(head.diagram().name, "renamed");
        assert_eq!(head.events().len(), 1);
        assert_eq!(head.events()[0].revision, 1);
        // The diagram object's whole-object version was bumped.
        assert_eq!(head.version_of(ObjectId::from(uid(1)), fields::OBJECT), 1);
        assert_eq!(head.version_of(ObjectId::from(uid(1)), fields::NAME), 1);
        assert_eq!(head.state_hash(), applied.state_hash());
    }

    #[test]
    fn future_base_revisions_conflict_and_stale_base_revisions_rebase_when_clean() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("first");

        // Future base_revision (> head revision) is rejected with RevisionConflict.
        let error = head
            .submit(&batch(
                5,
                11,
                vec![Operation::RenameDiagram("future".into())],
            ))
            .unwrap_err();
        assert_eq!(
            error,
            DiagramError::RevisionConflict {
                base_revision: 5,
                current_revision: 1,
            }
        );
        assert_eq!(error.code(), "revision_conflict");
        assert_eq!(head.revision(), 1, "the failed batch changed nothing");
        assert_eq!(head.diagram().name, "one");

        // Stale base_revision (< head revision) with no conflicting preconditions
        // rebases automatically to head.revision + 1 (Spec §5.1).
        let rebased = head
            .submit(&batch(0, 12, vec![Operation::RenameDiagram("two".into())]))
            .expect("rebases cleanly");
        assert_eq!(rebased.revision, 2);
        assert_eq!(head.revision(), 2);
        assert_eq!(head.diagram().name, "two");
    }

    #[test]
    fn duplicate_command_ids_are_per_actor_and_survive_compaction() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("first");
        let mut repeat = batch(1, 10, vec![Operation::RenameDiagram("two".into())]);
        repeat.command_id = CommandId::from(uid(10)); // same actor + same command
        let error = head.submit(&repeat).unwrap_err();
        assert_eq!(
            error,
            DiagramError::DuplicateCommand {
                command_id: CommandId::from(uid(10)),
            }
        );
        assert_eq!(head.revision(), 1);

        // Compact the event log: the same actor's duplicate must STILL be rejected.
        assert_eq!(head.compact(1), 1);
        assert!(head.events().is_empty());
        assert_eq!(
            head.submit(&repeat).unwrap_err(),
            DiagramError::DuplicateCommand {
                command_id: CommandId::from(uid(10)),
            }
        );

        // A different actor using the same command_id is distinct (Spec §5).
        let mut other_actor = repeat;
        other_actor.actor = ActorId::from(uid(99));
        head.submit(&other_actor)
            .expect("distinct actor with same command_id succeeds");
        assert_eq!(head.revision(), 2);
    }

    #[test]
    fn field_version_preconditions_gate_stale_edits() {
        let mut head = DocumentHead::new(diagram());
        let mut first = batch(0, 10, vec![Operation::RenameDiagram("one".into())]);
        first.preconditions = vec![Precondition {
            object_id: ObjectId::from(uid(1)),
            field: fields::NAME,
            expected_version: 0,
        }];
        head.submit(&first).expect("version 0 holds");

        // A second edit still pinning version 0 of the diagram name is stale
        // and reports the current value (Spec §5.1).
        let mut stale = batch(1, 11, vec![Operation::RenameDiagram("two".into())]);
        stale.preconditions = vec![Precondition {
            object_id: ObjectId::from(uid(1)),
            field: fields::NAME,
            expected_version: 0,
        }];
        let error = head.submit(&stale).unwrap_err();
        assert_eq!(
            error,
            DiagramError::PreconditionFailed {
                object: ObjectId::from(uid(1)),
                field: fields::NAME,
                expected_version: 0,
                current_version: 1,
                current_value: Some("one".into()),
            }
        );
        assert_eq!(error.code(), "precondition_failed");

        // The same edit pinning version 1 applies.
        let mut fresh = batch(1, 12, vec![Operation::RenameDiagram("two".into())]);
        fresh.preconditions = vec![Precondition {
            object_id: ObjectId::from(uid(1)),
            field: fields::NAME,
            expected_version: 1,
        }];
        head.submit(&fresh).expect("version 1 holds");
        assert_eq!(head.diagram().name, "two");
    }

    #[test]
    fn failed_batches_leave_the_head_untouched() {
        let mut head = DocumentHead::new(diagram());
        let before = head.snapshot();
        // A batch whose operation is invalid (oversized diagram name).
        let error = head
            .submit(&batch(
                0,
                10,
                vec![Operation::RenameDiagram("x".repeat(300))],
            ))
            .unwrap_err();
        assert!(matches!(error, DiagramError::Validation(_)));
        assert_eq!(head.snapshot(), before);
    }

    #[test]
    fn snapshot_replay_round_trips_with_versions() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        let snapshot = head.snapshot();
        head.submit(&batch(1, 11, vec![Operation::RenameDiagram("two".into())]))
            .expect("2");
        head.submit(&batch(
            2,
            12,
            vec![Operation::RenameDiagram("three".into())],
        ))
        .expect("3");

        // Rebuild from the revision-1 snapshot plus its event tail.
        let tail: Vec<_> = head.events_after(snapshot.revision).to_vec();
        assert_eq!(tail.len(), 2);
        let rebuilt = DocumentHead::replay(snapshot, tail).expect("replays");
        // The retained logs differ (the rebuild kept only the tail), so the
        // equality that matters is state, revision, hash and versions.
        assert_eq!(rebuilt.revision(), head.revision());
        assert_eq!(rebuilt.diagram(), head.diagram());
        assert_eq!(rebuilt.state_hash(), head.state_hash());
        assert_eq!(rebuilt.versions(), head.versions());
    }

    #[test]
    fn replay_detects_revision_gaps_and_hash_mismatches() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        let snapshot = head.snapshot();

        let mut gapped = head.events().to_vec();
        gapped[0].revision = 5;
        let error = DocumentHead::replay(snapshot.clone(), gapped).unwrap_err();
        assert!(matches!(error, DiagramError::CorruptHistory { .. }));

        let mut tampered = head.events().to_vec();
        tampered[0].state_hash = [0u8; 32];
        let error = DocumentHead::replay(snapshot, tampered).unwrap_err();
        assert!(matches!(error, DiagramError::CorruptHistory { .. }));
    }

    #[test]
    fn from_snapshot_verifies_the_hash() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        let mut snapshot = head.snapshot();
        snapshot.state_hash = [7u8; 32];
        let error = DocumentHead::from_snapshot(snapshot).unwrap_err();
        assert!(matches!(error, DiagramError::CorruptHistory { .. }));
    }

    #[test]
    fn compact_drops_only_eligible_events() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        head.submit(&batch(1, 11, vec![Operation::RenameDiagram("two".into())]))
            .expect("2");
        let snapshot = head.snapshot();
        assert_eq!(head.compact(1), 1, "drops event revision 1");
        assert_eq!(head.events().len(), 1);
        assert_eq!(head.events()[0].revision, 2);
        assert_eq!(head.events_after(1).len(), 1);
        assert!(head.events_after(2).is_empty());
        assert_eq!(head.snapshot(), snapshot, "compaction keeps the head");
    }

    #[test]
    fn install_committed_applies_remote_events() {
        let mut authority = DocumentHead::new(diagram());
        let applied = authority
            .submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        let event = applied.event().clone();

        let mut follower = DocumentHead::new(diagram());
        follower.install_committed(&event).expect("installs");
        assert_eq!(follower.diagram().name, "one");
        assert_eq!(follower.revision(), 1);
        assert_eq!(follower.state_hash(), authority.state_hash());
        assert_eq!(
            follower.versions(),
            authority.versions(),
            "version tables fold identically"
        );
    }

    #[test]
    fn preconditions_pin_the_whole_object() {
        let mut head = DocumentHead::new(diagram());
        let pins = head.preconditions_for(&[ObjectId::from(uid(1))]);
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].field, fields::OBJECT);
        assert_eq!(pins[0].expected_version, 0, "untracked objects are at 0");

        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        let pins = head.preconditions_for(&[ObjectId::from(uid(1))]);
        assert_eq!(pins[0].expected_version, 1);
    }

    #[test]
    fn head_snapshot_round_trips() {
        let mut head = DocumentHead::new(diagram());
        head.submit(&batch(0, 10, vec![Operation::RenameDiagram("one".into())]))
            .expect("1");
        let snapshot = head.snapshot();
        assert_eq!(snapshot.revision, 1);
        let rebuilt = DocumentHead::from_snapshot(snapshot).expect("valid");
        assert_eq!(rebuilt.diagram(), head.diagram());
        assert_eq!(rebuilt.versions(), head.versions());
        assert!(rebuilt.events().is_empty(), "snapshots carry no events");
    }
}
