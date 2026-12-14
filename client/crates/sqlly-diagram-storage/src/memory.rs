//! In-memory repository: the semantics reference for the trait, available on
//! every target (tests, WASM, and native hosts that want a scratch store).
//!
//! It mirrors the SQLite backend's guarantees exactly — transaction-per-batch
//! with head compare, receipt dedupe that survives compaction, snapshot
//! thresholds, replay validation on open, a rolling backup ring — so the
//! shared test suite runs unchanged against both.

use crate::clock::Clock;
use crate::encoding;
use crate::error::{Result, StorageError};
use crate::policy::{BackupPolicy, SnapshotPolicy};
use crate::records::{
    AcceptedEvent, AppendBatch, AppendOutcome, BackupInfo, DiagramRecord, DiagramSummary,
    OpenedDiagram, ReceiptKey, ReceiptRecord, ReceiveBatch, ReceiveOutcome, SnapshotRecord,
    SnapshotState, SnapshotTaken, SourceConnectionMapping, cloned_document, cloned_record,
    cloned_source_connections, encode_new_diagram, events_since_snapshot,
    validate_batch_shape_with_keys, validate_batch_target, validate_source_connections,
};
use crate::replay::{
    self, OpenRows, ReplayValidator, Structural, rename_document, verify_head_document_and_encode,
};
use crate::traits::DiagramRepository;
use sqlly_diagram_model::document::Diagram;
use sqlly_diagram_model::ids::{ActorId, CommandId, DiagramId};
use sqlly_diagram_model::view::PersonalView;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::ops::Bound;
use std::sync::{Arc, Mutex};

/// Everything the store persists, minus the backup ring (backups hold their
/// own frozen copy of this).
#[derive(Clone, Default)]
struct StoreData {
    diagrams: BTreeMap<DiagramId, DiagramRow>,
    /// `events[diagram][revision]`.
    events: BTreeMap<DiagramId, BTreeMap<u64, StoredEvent>>,
    /// Index of `(actor_id, command_id)` currently present in `events[diagram]`,
    /// mirroring SQLite's `UNIQUE(diagram_id, actor_id, command_id)`.
    event_keys: BTreeMap<DiagramId, HashSet<(ActorId, CommandId)>>,
    receipts: BTreeMap<ReceiptKey, ReceiptRecord>,
    views: BTreeMap<DiagramId, PersonalView>,
    source_connections: BTreeMap<DiagramId, SourceConnectionMapping>,
}

#[derive(Clone)]
struct DiagramRow {
    record: DiagramRecord,
    snapshot_blob: Arc<[u8]>,
    snapshot_hash: [u8; 32],
}

#[derive(Clone)]
struct StoredEvent {
    actor_id: ActorId,
    command_id: CommandId,
    blob: Arc<[u8]>,
}

struct MemoryBackup {
    seq: u32,
    taken_at_millis: u64,
    data: StoreData,
}

/// In-memory [`DiagramRepository`].
///
/// Clone via [`MemoryRepository::clone_handle`] to get a second handle onto
/// the same store (the concurrent-writer shape). All methods lock an inner
/// mutex; there is no re-entrancy.
pub struct MemoryRepository {
    inner: Arc<Mutex<StoreInner>>,
}

struct StoreInner {
    data: StoreData,
    backups: VecDeque<MemoryBackup>,
    next_backup_seq: u32,
    clock: Arc<dyn Clock>,
    snapshots: SnapshotPolicy,
    backups_policy: BackupPolicy,
    validator: Arc<dyn ReplayValidator>,
}

impl MemoryRepository {
    /// An empty store with the spec-default policies and the structural
    /// replay validator.
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self::with_config(
            clock,
            SnapshotPolicy::default(),
            BackupPolicy::default(),
            Arc::new(Structural),
        )
    }

    /// An empty store with explicit policy and validator.
    pub fn with_config(
        clock: Arc<dyn Clock>,
        snapshots: SnapshotPolicy,
        backups: BackupPolicy,
        validator: Arc<dyn ReplayValidator>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(StoreInner {
                data: StoreData::default(),
                backups: VecDeque::new(),
                next_backup_seq: 1,
                clock,
                snapshots,
                backups_policy: backups,
                validator,
            })),
        }
    }

    /// A second handle onto the same store: two "processes" that race on
    /// head-revision compares.
    #[must_use]
    pub fn clone_handle(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }

    /// The store's snapshot policy (tests assert against it).
    #[must_use]
    pub fn snapshot_policy(&self) -> SnapshotPolicy {
        self.inner
            .lock()
            .expect("memory store mutex poisoned")
            .snapshots
    }

    /// Replace the store's contents with the newest backup in the ring —
    /// the in-memory analog of restoring a backup file over a damaged
    /// store. The host decides when that is acceptable; `open` itself never
    /// restores.
    pub fn restore_newest_backup(&self) -> Result<bool> {
        let mut inner = self.lock();
        match inner.backups.pop_front() {
            Some(backup) => {
                inner.data = backup.data;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, StoreInner> {
        self.inner.lock().expect("memory store mutex poisoned")
    }

    /// Cut a backup of the whole store into the ring (rotation applied).
    fn cut_backup_locked(inner: &mut StoreInner) -> BackupInfo {
        let keep = inner.backups_policy.keep.max(1);
        while inner.backups.len() + 1 > keep as usize {
            inner.backups.pop_back();
        }
        let seq = inner.next_backup_seq;
        inner.next_backup_seq = inner.next_backup_seq.wrapping_add(1).max(1);
        let taken_at = inner.clock.now_millis();
        inner.backups.push_front(MemoryBackup {
            seq,
            taken_at_millis: taken_at,
            data: inner.data.clone(),
        });
        BackupInfo {
            seq,
            taken_at_millis: taken_at,
            path: None,
        }
    }

    /// Insert a new diagram row with its revision-0 snapshot.
    fn insert_diagram_locked(
        inner: &mut StoreInner,
        mut record: DiagramRecord,
        blob: Vec<u8>,
    ) -> Result<DiagramRecord> {
        if inner.data.diagrams.contains_key(&record.id) {
            return Err(StorageError::Invalid(format!(
                "diagram {} already exists",
                record.id
            )));
        }
        record.updated_at_millis = inner.clock.now_millis();
        inner.data.diagrams.insert(
            record.id,
            DiagramRow {
                snapshot_hash: encoding::snapshot_hash(&blob),
                record: record.clone(),
                snapshot_blob: Arc::from(blob),
            },
        );
        Ok(record)
    }

    /// Shared commit path for `append` (strict) and `receive` (dedupe
    /// first). Holds the lock across the whole logical transaction; there
    /// is no interleaving, so the head compare and the writes are atomic.
    fn commit(
        &self,
        diagram_id: DiagramId,
        expected_head: u64,
        entries: Vec<AcceptedEvent>,
        post_state: &Diagram,
        dedupe: bool,
    ) -> Result<CommitOutcome> {
        validate_batch_target(diagram_id, &entries, post_state)?;
        // Validate, parse UUIDs, and encode every blob up front without
        // cloning `AcceptedEvent` or holding the lock.
        let mut prepared = Vec::with_capacity(entries.len());
        for entry in entries {
            encoding::validate_committed_batch(&entry.event)?;
            let actor_id = entry.actor()?;
            let command_id = entry.command()?;
            let blob: Arc<[u8]> = Arc::from(encoding::encode_event(&entry.event));
            let key = ReceiptKey {
                diagram_id,
                actor_id,
                command_id,
            };
            prepared.push((entry, key, blob));
        }

        let mut inner = self.lock();

        // The diagram row anchors every check below.
        let current_head = {
            let row = inner
                .data
                .diagrams
                .get(&diagram_id)
                .ok_or(StorageError::UnknownDiagram {
                    diagram: diagram_id,
                })?;
            events_since_snapshot(
                row.record.head_revision,
                row.record.snapshot_revision,
                diagram_id,
            )?;
            row.record.head_revision
        };

        if dedupe {
            let mut recorded: Vec<ReceiptRecord> = Vec::new();
            for (entry, key, _) in &prepared {
                if let Some(stored) = inner.data.receipts.get(key) {
                    if stored.request_hash != entry.request_hash {
                        return Err(StorageError::ReceiptHashMismatch {
                            actor_id: key.actor_id,
                            command_id: key.command_id,
                        });
                    }
                    recorded.push(stored.clone());
                }
            }
            if recorded.len() == prepared.len() {
                return Ok(CommitOutcome::Duplicate(recorded));
            }
            if !recorded.is_empty() {
                return Err(StorageError::PartialReceive {
                    diagram: diagram_id,
                    reason: "some commands in the batch were already received".to_owned(),
                });
            }
        }

        // Validate shape on the entries before mutating anything.
        {
            let entries_ref: Vec<(ActorId, CommandId, &AcceptedEvent)> = prepared
                .iter()
                .map(|(e, k, _)| (k.actor_id, k.command_id, e))
                .collect();
            validate_batch_shape_with_keys(expected_head, &entries_ref)?;
        }
        if current_head != expected_head {
            return Err(StorageError::HeadConflict {
                expected: expected_head,
                actual: current_head,
            });
        }
        let now = inner.clock.now_millis();

        for (_, key, _) in &prepared {
            if !dedupe && inner.data.receipts.contains_key(key) {
                return Err(StorageError::DuplicateCommand {
                    diagram: diagram_id,
                    actor: key.actor_id,
                    command: key.command_id,
                });
            }
            if inner
                .data
                .event_keys
                .get(&diagram_id)
                .is_some_and(|keys| keys.contains(&(key.actor_id, key.command_id)))
            {
                return Err(StorageError::DuplicateCommand {
                    diagram: diagram_id,
                    actor: key.actor_id,
                    command: key.command_id,
                });
            }
        }

        let entry_count = prepared.len() as u64;

        // Write phase: events + receipts + head update.
        {
            let data = &mut inner.data;
            let events = data.events.entry(diagram_id).or_default();
            let event_keys = data.event_keys.entry(diagram_id).or_default();
            for (entry, key, blob) in prepared {
                events.insert(
                    entry.event.revision,
                    StoredEvent {
                        actor_id: key.actor_id,
                        command_id: key.command_id,
                        blob,
                    },
                );
                event_keys.insert((key.actor_id, key.command_id));
                data.receipts.insert(
                    key,
                    ReceiptRecord {
                        key,
                        request_hash: entry.request_hash,
                        result: entry.result,
                    },
                );
            }
        }

        let head = expected_head + entry_count;
        let snapshot_revision_before =
            {
                let row = inner.data.diagrams.get_mut(&diagram_id).ok_or(
                    StorageError::UnknownDiagram {
                        diagram: diagram_id,
                    },
                )?;
                let before = row.record.snapshot_revision;
                row.record.head_revision = head;
                row.record.updated_at_millis = now;
                row.record.name = post_state.name.clone();
                before
            };

        // Snapshot threshold, same transaction as the writes.
        let snapshot = Self::maybe_snapshot_locked(
            &mut inner,
            diagram_id,
            snapshot_revision_before,
            post_state,
            head,
        )?;

        Ok(CommitOutcome::Applied(AppendOutcome {
            head_revision: head,
            events_written: entry_count,
            snapshot,
        }))
    }

    /// Snapshot if the policy trips; prunes contiguous events ≤ head in the
    /// same transaction.
    fn maybe_snapshot_locked(
        inner: &mut StoreInner,
        diagram_id: DiagramId,
        snapshot_revision_before: u64,
        post_state: &Diagram,
        head: u64,
    ) -> Result<Option<SnapshotTaken>> {
        let events_since = events_since_snapshot(head, snapshot_revision_before, diagram_id)?;
        let bytes_since: u64 = if inner.snapshots.should_snapshot(events_since, 0) {
            0
        } else {
            inner
                .data
                .events
                .get(&diagram_id)
                .map(|events| {
                    events
                        .range((Bound::Excluded(snapshot_revision_before), Bound::Unbounded))
                        .map(|(_, e)| e.blob.len() as u64)
                        .sum()
                })
                .unwrap_or(0)
        };
        if !inner.snapshots.should_snapshot(events_since, bytes_since) {
            return Ok(None);
        }
        // Spec §12: rolling backups are cut before compaction too, so a
        // bad prune is recoverable.
        Self::cut_backup_locked(inner);
        let blob = encoding::encode_document(post_state)?;
        let hash = encoding::snapshot_hash(&blob);
        Ok(Some(Self::write_snapshot_encoded_locked(
            inner,
            diagram_id,
            post_state.name.as_str(),
            blob,
            hash,
            head,
        )?))
    }

    /// Write `document` — already established to be the state at
    /// `snapshotted_head` — as the snapshot at that revision, cutting a
    /// backup and pruning the events it absorbs.
    fn write_head_snapshot_encoded(
        &self,
        id: DiagramId,
        document: &Diagram,
        blob: Vec<u8>,
        hash: [u8; 32],
        snapshotted_head: u64,
        interleave: impl FnOnce(),
    ) -> Result<SnapshotRecord> {
        interleave();
        let mut inner = self.lock();
        let head = inner
            .data
            .diagrams
            .get(&id)
            .ok_or(StorageError::UnknownDiagram { diagram: id })?
            .record
            .head_revision;
        if head != snapshotted_head {
            return Err(StorageError::HeadConflict {
                expected: snapshotted_head,
                actual: head,
            });
        }
        // Backup before a forced compaction, same as an automatic one.
        Self::cut_backup_locked(&mut inner);
        let taken = Self::write_snapshot_encoded_locked(
            &mut inner,
            id,
            document.name.as_str(),
            blob,
            hash,
            head,
        )?;
        Ok(SnapshotRecord {
            revision: taken.revision,
            blob_len: taken.blob_len,
            blob_hash: hash,
            document: document.clone(),
        })
    }

    /// The write side of compaction: store pre-encoded blob + hash, move the
    /// snapshot pointer, prune via `BTreeMap::split_off`.
    fn write_snapshot_encoded_locked(
        inner: &mut StoreInner,
        diagram_id: DiagramId,
        name: &str,
        blob: Vec<u8>,
        hash: [u8; 32],
        at_revision: u64,
    ) -> Result<SnapshotTaken> {
        let row = inner
            .data
            .diagrams
            .get_mut(&diagram_id)
            .ok_or(StorageError::UnknownDiagram {
                diagram: diagram_id,
            })?;
        if at_revision < row.record.snapshot_revision {
            return Err(StorageError::Invalid(format!(
                "a snapshot cannot move backwards: the store is compacted to {}, the request names {at_revision}",
                row.record.snapshot_revision
            )));
        }
        let blob_len = blob.len();
        row.snapshot_blob = Arc::from(blob);
        row.snapshot_hash = hash;
        row.record.snapshot_revision = at_revision;
        row.record.updated_at_millis = inner.clock.now_millis();
        row.record.name = name.to_owned();
        let pruned = if let Some(events) = inner.data.events.get_mut(&diagram_id) {
            let kept = at_revision
                .checked_add(1)
                .map(|split_key| events.split_off(&split_key))
                .unwrap_or_default();
            let removed = std::mem::replace(events, kept);
            if let Some(keys) = inner.data.event_keys.get_mut(&diagram_id) {
                for ev in removed.values() {
                    keys.remove(&(ev.actor_id, ev.command_id));
                }
            }
            removed.len() as u64
        } else {
            0
        };
        Ok(SnapshotTaken {
            revision: at_revision,
            pruned_events: pruned,
            blob_len,
        })
    }
}

/// What `commit` decided.
enum CommitOutcome {
    /// Fresh batch, written.
    Applied(AppendOutcome),
    /// Receive-mode redelivery: every command already had a receipt.
    /// Nothing was rewritten.
    Duplicate(Vec<ReceiptRecord>),
}

impl DiagramRepository for MemoryRepository {
    fn create(&self, record: DiagramRecord, initial_document: &Diagram) -> Result<DiagramRecord> {
        let blob = encode_new_diagram(&record, initial_document)?;
        let mut inner = self.lock();
        Self::insert_diagram_locked(&mut inner, record, blob)
    }

    fn open(&self, id: DiagramId) -> Result<OpenedDiagram> {
        const OPEN_REPAIR_ATTEMPTS: usize = 8;
        for _ in 0..OPEN_REPAIR_ATTEMPTS {
            let (rows, observed, validator) = {
                let inner = self.lock();
                let row = inner
                    .data
                    .diagrams
                    .get(&id)
                    .ok_or(StorageError::UnknownDiagram { diagram: id })?
                    .clone();
                let observed = (row.record.head_revision, row.record.snapshot_revision);
                let event_rows: Vec<replay::EventRow> = inner
                    .data
                    .events
                    .get(&id)
                    .map(|events| {
                        events
                            .range((
                                Bound::Excluded(row.record.snapshot_revision),
                                Bound::Unbounded,
                            ))
                            .map(|(rev, e)| replay::EventRow {
                                revision: *rev,
                                actor_id: e.actor_id,
                                command_id: e.command_id,
                                event_blob: e.blob.to_vec(),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let rows = OpenRows {
                    record: row.record,
                    snapshot_blob: row.snapshot_blob.to_vec(),
                    snapshot_hash: row.snapshot_hash,
                    event_rows,
                };
                (rows, observed, Arc::clone(&inner.validator))
            };

            let plan = replay::open_core(id, rows, validator.as_ref())?;
            let repair = plan.repair;
            let mut opened = OpenedDiagram {
                record: plan.record,
                snapshot: plan.snapshot,
                document: plan.document,
                replayed_events: plan.replayed,
                repair,
            };

            let Some(repair) = repair else {
                return Ok(opened);
            };

            // Repair path: re-check that the row has not moved under us,
            // cut a backup, then roll the head back and drop orphaned rows,
            // mirroring the SQLite write-back.
            let mut inner = self.lock();
            let current = {
                let row = inner
                    .data
                    .diagrams
                    .get(&id)
                    .ok_or(StorageError::UnknownDiagram { diagram: id })?;
                (row.record.head_revision, row.record.snapshot_revision)
            };
            if current != observed {
                continue;
            }
            Self::cut_backup_locked(&mut inner);
            let now = inner.clock.now_millis();
            let row = inner
                .data
                .diagrams
                .get_mut(&id)
                .ok_or(StorageError::UnknownDiagram { diagram: id })?;
            row.record.head_revision = repair.rolled_back_to;
            row.record.updated_at_millis = now;
            if let Some(events) = inner.data.events.get_mut(&id)
                && let Some(split_key) = repair.rolled_back_to.checked_add(1)
            {
                let orphans = events.split_off(&split_key);
                if let Some(keys) = inner.data.event_keys.get_mut(&id) {
                    for ev in orphans.values() {
                        keys.remove(&(ev.actor_id, ev.command_id));
                    }
                }
            }
            opened.record.head_revision = repair.rolled_back_to;
            return Ok(opened);
        }
        Err(StorageError::Io(format!(
            "diagram {id} kept changing while its event log was being repaired; open it again"
        )))
    }

    fn append(&self, batch: AppendBatch) -> Result<AppendOutcome> {
        match self.commit(
            batch.diagram_id,
            batch.expected_head,
            batch.entries,
            &batch.post_state,
            false,
        )? {
            CommitOutcome::Applied(outcome) => Ok(outcome),
            // Dedupe only runs in receive mode; strict append reports
            // duplicates through the receipts/events UNIQUE checks above.
            CommitOutcome::Duplicate(..) => unreachable!("append runs without dedupe"),
        }
    }

    fn receive(&self, batch: ReceiveBatch) -> Result<ReceiveOutcome> {
        match self.commit(
            batch.diagram_id,
            batch.expected_head,
            batch.entries,
            &batch.post_state,
            true,
        )? {
            CommitOutcome::Applied(outcome) => Ok(ReceiveOutcome::Applied(outcome)),
            CommitOutcome::Duplicate(receipts) => Ok(ReceiveOutcome::Duplicate(receipts)),
        }
    }

    fn load_snapshot(&self, id: DiagramId) -> Result<SnapshotRecord> {
        let inner = self.lock();
        let row = inner
            .data
            .diagrams
            .get(&id)
            .ok_or(StorageError::UnknownDiagram { diagram: id })?;
        // Hash check on every read, not only on open.
        if encoding::snapshot_hash(&row.snapshot_blob) != row.snapshot_hash {
            return Err(StorageError::Corrupt {
                diagram: id,
                reason: "snapshot hash does not match the stored bytes".to_owned(),
                backup: None,
            });
        }
        let document = encoding::decode_document(id, &row.snapshot_blob)?;
        Ok(SnapshotRecord {
            revision: row.record.snapshot_revision,
            blob_len: row.snapshot_blob.len(),
            blob_hash: row.snapshot_hash,
            document,
        })
    }

    fn snapshot_state(&self, id: DiagramId) -> Result<SnapshotState> {
        let inner = self.lock();
        let row = inner
            .data
            .diagrams
            .get(&id)
            .ok_or(StorageError::UnknownDiagram { diagram: id })?;
        let event_bytes_since: u64 = inner
            .data
            .events
            .get(&id)
            .map(|events| {
                events
                    .range((
                        Bound::Excluded(row.record.snapshot_revision),
                        Bound::Unbounded,
                    ))
                    .map(|(_, e)| e.blob.len() as u64)
                    .sum()
            })
            .unwrap_or(0);
        SnapshotState::from_revisions(
            row.record.head_revision,
            row.record.snapshot_revision,
            event_bytes_since,
            id,
        )
    }

    fn snapshot_now(&self, id: DiagramId, document: &Diagram) -> Result<SnapshotRecord> {
        let (head, blob, hash) = verify_head_document_and_encode(self, id, document)?;
        self.write_head_snapshot_encoded(id, document, blob, hash, head, || {})
    }

    fn rename(&self, id: DiagramId, new_name: &str) -> Result<DiagramRecord> {
        rename_document(self, id, new_name, |document, head| {
            let blob = encoding::encode_document(document)?;
            let hash = encoding::snapshot_hash(&blob);
            self.write_head_snapshot_encoded(id, document, blob, hash, head, || {})?;
            self.record(id)
        })
    }

    fn clone_diagram_with_id(
        &self,
        source_id: DiagramId,
        new_id: DiagramId,
        new_name: &str,
        fresh_ids: bool,
    ) -> Result<DiagramRecord> {
        if new_id == source_id {
            return Err(StorageError::Invalid(
                "a clone needs a diagram id of its own".to_owned(),
            ));
        }
        let opened = self.open(source_id)?;
        let document = cloned_document(&opened.document, new_id, new_name, fresh_ids);
        let record = cloned_record(new_id, &document);
        let blob = encode_new_diagram(&record, &document)?;

        let mut inner = self.lock();
        let record = Self::insert_diagram_locked(&mut inner, record, blob)?;
        if let Some(mapping) = inner.data.source_connections.get(&source_id).cloned() {
            let mapping = cloned_source_connections(&mapping, new_id, fresh_ids);
            validate_source_connections(&mapping)?;
            if !mapping.is_empty() {
                inner.data.source_connections.insert(new_id, mapping);
            }
        }
        Ok(record)
    }

    fn receipt(&self, key: ReceiptKey) -> Result<Option<ReceiptRecord>> {
        Ok(self.lock().data.receipts.get(&key).cloned())
    }

    fn load_view_state(&self, id: DiagramId) -> Result<Option<PersonalView>> {
        Ok(self.lock().data.views.get(&id).cloned())
    }

    fn save_view_state(&self, id: DiagramId, view: &PersonalView) -> Result<()> {
        let mut inner = self.lock();
        if !inner.data.diagrams.contains_key(&id) {
            return Err(StorageError::UnknownDiagram { diagram: id });
        }
        inner.data.views.insert(id, view.clone());
        Ok(())
    }

    fn delete_view_state(&self, id: DiagramId) -> Result<()> {
        self.lock().data.views.remove(&id);
        Ok(())
    }

    fn load_source_connections(&self, id: DiagramId) -> Result<Option<SourceConnectionMapping>> {
        let inner = self.lock();
        if !inner.data.diagrams.contains_key(&id) {
            return Err(StorageError::UnknownDiagram { diagram: id });
        }
        Ok(inner
            .data
            .source_connections
            .get(&id)
            .filter(|mapping| !mapping.is_empty())
            .cloned())
    }

    fn save_source_connections(
        &self,
        id: DiagramId,
        mapping: &SourceConnectionMapping,
    ) -> Result<()> {
        validate_source_connections(mapping)?;
        let mut inner = self.lock();
        if !inner.data.diagrams.contains_key(&id) {
            return Err(StorageError::UnknownDiagram { diagram: id });
        }
        if mapping.is_empty() {
            inner.data.source_connections.remove(&id);
        } else {
            inner.data.source_connections.insert(id, mapping.clone());
        }
        Ok(())
    }

    fn list(&self) -> Result<Vec<DiagramSummary>> {
        let mut summaries: Vec<DiagramSummary> = self
            .lock()
            .data
            .diagrams
            .values()
            .map(|row| row.record.clone())
            .collect();
        summaries.sort_by(|a, b| {
            b.updated_at_millis
                .cmp(&a.updated_at_millis)
                .then_with(|| a.id.as_uuid().cmp(&b.id.as_uuid()))
        });
        Ok(summaries)
    }

    fn delete(&self, id: DiagramId) -> Result<()> {
        let mut inner = self.lock();
        if inner.data.diagrams.remove(&id).is_none() {
            return Err(StorageError::UnknownDiagram { diagram: id });
        }
        inner.data.events.remove(&id);
        inner.data.event_keys.remove(&id);
        let stale: Vec<ReceiptKey> = inner
            .data
            .receipts
            .keys()
            .filter(|k| k.diagram_id == id)
            .copied()
            .collect();
        for key in stale {
            inner.data.receipts.remove(&key);
        }
        inner.data.views.remove(&id);
        inner.data.source_connections.remove(&id);
        Ok(())
    }

    fn backups(&self) -> Result<Vec<BackupInfo>> {
        let inner = self.lock();
        Ok(inner
            .backups
            .iter()
            .map(|b| BackupInfo {
                seq: b.seq,
                taken_at_millis: b.taken_at_millis,
                path: None,
            })
            .collect())
    }

    fn record(&self, id: DiagramId) -> Result<DiagramRecord> {
        self.lock()
            .data
            .diagrams
            .get(&id)
            .map(|row| row.record.clone())
            .ok_or(StorageError::UnknownDiagram { diagram: id })
    }
}

#[cfg(test)]
impl MemoryRepository {
    /// Simulate a torn write: drop the last `count` event rows but leave
    /// `head_revision` untouched (the SQLite suite deletes the same rows
    /// with raw SQL).
    pub(crate) fn test_truncate_tail(&self, id: DiagramId, count: u64) {
        let mut inner = self.lock();
        let head = inner
            .data
            .diagrams
            .get(&id)
            .map(|row| row.record.head_revision)
            .unwrap_or(0);
        let data = &mut inner.data;
        if let Some(events) = data.events.get_mut(&id) {
            let keys = data.event_keys.get_mut(&id);
            let mut removed_keys = Vec::new();
            for rev in (head - count + 1)..=head {
                if let Some(ev) = events.remove(&rev) {
                    removed_keys.push((ev.actor_id, ev.command_id));
                }
            }
            if let Some(keys) = keys {
                for pair in removed_keys {
                    keys.remove(&pair);
                }
            }
        }
    }

    /// Simulate a torn head update: set `head_revision` without touching
    /// the event rows (the SQLite suite does the same with raw SQL).
    pub(crate) fn test_rewind_head(&self, id: DiagramId, head: u64) {
        let mut inner = self.lock();
        if let Some(row) = inner.data.diagrams.get_mut(&id) {
            row.record.head_revision = head;
        }
    }

    /// Simulate bit rot in one event blob.
    pub(crate) fn test_corrupt_event(&self, id: DiagramId, revision: u64) {
        let mut inner = self.lock();
        if let Some(events) = inner.data.events.get_mut(&id)
            && let Some(event) = events.get_mut(&revision)
        {
            let mut corrupted = event.blob.to_vec();
            corrupted[0] ^= 0xFF;
            event.blob = Arc::from(corrupted);
        }
    }

    /// Simulate a mid-log hole: drop one event row, keep later rows.
    pub(crate) fn test_punch_hole(&self, id: DiagramId, revision: u64) {
        let mut inner = self.lock();
        if let Some(events) = inner.data.events.get_mut(&id)
            && let Some(ev) = events.remove(&revision)
            && let Some(keys) = inner.data.event_keys.get_mut(&id)
        {
            keys.remove(&(ev.actor_id, ev.command_id));
        }
    }

    /// Corrupt the stored snapshot hash column.
    pub(crate) fn test_corrupt_snapshot_hash(&self, id: DiagramId) {
        let mut inner = self.lock();
        if let Some(row) = inner.data.diagrams.get_mut(&id) {
            row.snapshot_hash = [0xAA; 32];
        }
    }
}

#[cfg(test)]
mod tests {
    use super::MemoryRepository;
    use crate::policy::{BackupPolicy, SnapshotPolicy};
    use crate::replay::Structural;
    use crate::testing::{self, SuiteHooks};
    use crate::traits::DiagramRepository;
    use std::sync::Arc;

    /// Hooks that drive the shared suite against one in-process store: the
    /// row-surgery closures mutate the same store the repo fronts, and
    /// `second_handle` hands out another handle onto it.
    struct MemoryHarness {
        repo: Box<dyn DiagramRepository>,
        hooks: SuiteHooks<'static>,
    }

    fn harness() -> MemoryHarness {
        harness_with_policy(SnapshotPolicy::default())
    }

    fn harness_with_policy(policy: SnapshotPolicy) -> MemoryHarness {
        let repo = MemoryRepository::with_config(
            testing::fixed_clock(),
            policy,
            BackupPolicy::default(),
            Arc::new(testing::RenameApplier),
        );
        // One extra handle for the hooks: their closures only need to reach
        // the same store's rows.
        let hook_handle = repo.clone_handle();
        let corruptor = hook_handle.clone_handle();
        let holer = hook_handle.clone_handle();
        let truncator = hook_handle.clone_handle();
        let hasher = hook_handle.clone_handle();
        let second = hook_handle.clone_handle();
        let hooks = SuiteHooks {
            fresh: Box::new(|| {
                Box::new(MemoryRepository::with_config(
                    testing::fixed_clock(),
                    SnapshotPolicy::default(),
                    BackupPolicy::default(),
                    Arc::new(testing::RenameApplier),
                ))
            }),
            fresh_with_policy: Box::new(|policy| {
                Box::new(MemoryRepository::with_config(
                    testing::fixed_clock(),
                    policy,
                    BackupPolicy::default(),
                    Arc::new(testing::RenameApplier),
                ))
            }),
            fresh_with_validator: Box::new(|validator| {
                let first = MemoryRepository::with_config(
                    testing::fixed_clock(),
                    SnapshotPolicy::default(),
                    BackupPolicy::default(),
                    validator,
                );
                let second = first.clone_handle();
                (Box::new(first), Box::new(second))
            }),
            fresh_structural: Box::new(|| {
                Box::new(MemoryRepository::with_config(
                    testing::fixed_clock(),
                    SnapshotPolicy::default(),
                    BackupPolicy::default(),
                    Arc::new(Structural),
                ))
            }),
            fresh_with_rejecting_validator: Box::new(|| {
                Box::new(MemoryRepository::with_config(
                    testing::fixed_clock(),
                    SnapshotPolicy::default(),
                    BackupPolicy::default(),
                    Arc::new(testing::RejectEverything),
                ))
            }),
            second_handle: Box::new(move || Box::new(second.clone_handle())),
            rewind_head: {
                let rewriter = hook_handle.clone_handle();
                Box::new(move |id, head| rewriter.test_rewind_head(id, head))
            },
            truncate_tail: Box::new(move |id, count| truncator.test_truncate_tail(id, count)),
            corrupt_event: Box::new(move |id, revision| corruptor.test_corrupt_event(id, revision)),
            punch_hole: Box::new(move |id, revision| holer.test_punch_hole(id, revision)),
            corrupt_snapshot_hash: Box::new(move |id| hasher.test_corrupt_snapshot_hash(id)),
        };
        MemoryHarness {
            repo: Box::new(repo),
            hooks,
        }
    }

    #[test]
    fn create_open_round_trip() {
        testing::create_open_round_trip(harness().repo.as_ref());
    }

    #[test]
    fn unknown_diagram_is_reported() {
        testing::unknown_diagram_is_reported(harness().repo.as_ref());
    }

    #[test]
    fn append_replay_determinism() {
        let h = harness();
        testing::append_replay_determinism(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn head_conflict_is_reported() {
        let h = harness();
        testing::head_conflict_is_reported(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn receipt_dedupe() {
        testing::receipt_dedupe(harness().repo.as_ref());
    }

    #[test]
    fn partial_receive_is_rejected() {
        testing::partial_receive_is_rejected(harness().repo.as_ref());
    }

    #[test]
    fn append_rejects_duplicate_command() {
        testing::append_rejects_duplicate_command(harness().repo.as_ref());
    }

    #[test]
    fn snapshot_count_threshold() {
        testing::snapshot_count_threshold(harness().repo.as_ref());
    }

    #[test]
    fn snapshot_byte_threshold() {
        testing::snapshot_byte_threshold(&harness().hooks);
    }

    #[test]
    fn receipts_survive_compaction() {
        testing::receipts_survive_compaction(&harness().hooks);
    }

    #[test]
    fn backup_rotation() {
        testing::backup_rotation(&harness().hooks);
    }

    #[test]
    fn open_repair_truncated_tail() {
        let h = harness();
        testing::open_repair_truncated_tail(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn open_repair_advances_head() {
        let h = harness();
        testing::open_repair_advances_head(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn corrupt_event_fails_open() {
        let h = harness();
        testing::corrupt_event_fails_open(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn hole_in_log_fails_open() {
        let h = harness();
        testing::hole_in_log_fails_open(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn snapshot_hash_mismatch_fails_open() {
        let h = harness();
        testing::snapshot_hash_mismatch_fails_open(h.repo.as_ref(), &h.hooks);
    }

    #[test]
    fn replay_validator_failure() {
        testing::replay_validator_failure(&harness().hooks);
    }

    #[test]
    fn structural_replay_keeps_snapshot_state() {
        testing::structural_replay_keeps_snapshot_state(&harness().hooks);
    }

    #[test]
    fn view_state_crud() {
        testing::view_state_crud(harness().repo.as_ref());
    }

    #[test]
    fn forced_snapshot_checks_state() {
        testing::forced_snapshot_checks_state(harness().repo.as_ref());
    }

    #[test]
    fn delete_cascades() {
        testing::delete_cascades(harness().repo.as_ref());
    }

    #[test]
    fn create_rejects_duplicates_and_foreign_documents() {
        testing::create_rejects_duplicates_and_foreign_documents(harness().repo.as_ref());
    }

    #[test]
    fn list_is_sorted_by_recency() {
        testing::list_is_sorted_by_recency(harness().repo.as_ref());
    }

    #[test]
    fn receive_rejects_receipt_hash_mismatch() {
        testing::receive_rejects_receipt_hash_mismatch(harness().repo.as_ref());
    }

    #[test]
    fn rename_updates_record_and_snapshot() {
        testing::rename_updates_record_and_snapshot(harness().repo.as_ref());
    }

    #[test]
    fn clone_diagram_copies_state_and_connections() {
        testing::clone_diagram_copies_state_and_connections(harness().repo.as_ref());
    }

    #[test]
    fn source_connections_crud_and_cascade() {
        testing::source_connections_crud_and_cascade(harness().repo.as_ref());
    }

    #[test]
    fn concurrent_rename_detects_head_conflict() {
        testing::concurrent_rename_detects_head_conflict(&harness().hooks);
    }
}
