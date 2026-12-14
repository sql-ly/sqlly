//! Value types crossing the repository boundary.

use crate::encoding;
use crate::error::{Result, StorageError};
use sqlly_diagram_model::dialect::Dialect;
use sqlly_diagram_model::document::Diagram;
use sqlly_diagram_model::ids::{ActorId, CommandId, DiagramId, SourceId};
use sqlly_diagram_protocol::wire;
use std::collections::BTreeMap;

/// The `diagram` row, without the snapshot payload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiagramRecord {
    /// Diagram id (the row's primary key).
    pub id: DiagramId,
    /// Display name.
    pub name: String,
    /// SQL dialect the diagram targets.
    pub dialect: Dialect,
    /// Highest committed revision. 0 for a freshly created diagram.
    pub head_revision: u64,
    /// Revision the snapshot row was taken at (≤ head_revision).
    pub snapshot_revision: u64,
    /// Document format version the store first saw.
    pub format_version: u32,
    /// Last write, in millis since the epoch (injected clock).
    pub updated_at_millis: u64,
}

/// Listing entry for the open-diagram picker: a [`DiagramRecord`] without
/// its head detail, plus the stored name for sorting.
pub type DiagramSummary = DiagramRecord;

/// A decoded snapshot plus its integrity hash.
#[derive(Clone, Debug)]
pub struct SnapshotRecord {
    /// Revision the snapshot was taken at.
    pub revision: u64,
    /// The decoded canonical document at `revision`.
    pub document: Diagram,
    /// Encoded size of the snapshot blob.
    pub blob_len: usize,
    /// SHA-256 over the snapshot blob, as stored.
    pub blob_hash: [u8; 32],
}

/// Receipt lookup key: `(diagram, actor, command)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReceiptKey {
    /// Diagram the command was submitted to.
    pub diagram_id: DiagramId,
    /// Submitting actor.
    pub actor_id: ActorId,
    /// Command id (idempotency key).
    pub command_id: CommandId,
}

/// A stored receipt: proof that `(diagram, actor, command)` was processed,
/// with the request fingerprint and the recorded result.
///
/// Receipts persist independently of compacted event history (Spec §12) —
/// they are never pruned by snapshot compaction, so dedupe survives it.
/// The spec's receipt table deliberately carries no timestamp column, so
/// retry-window expiry is a *caller* decision: a host tracking retry
/// windows keeps its own submission timestamps and forces reconciliation
/// when they expire. The store never forgets a receipt on its own and
/// never silently reapplies an ambiguous command.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceiptRecord {
    /// Primary key triple.
    pub key: ReceiptKey,
    /// SHA-256 over the canonical `wire::CommandBatch` encoding (see
    /// [`crate::encoding::request_hash`]).
    pub request_hash: [u8; 32],
    /// The recorded result — accepted (with the commit revision) or the
    /// rejection.
    pub result: wire::CommandResult,
}

/// One accepted event plus the receipt row written with it.
#[derive(Clone, Debug)]
pub struct AcceptedEvent {
    /// The committed event (revision, command, actor, operations, state hash).
    pub event: wire::CommittedBatch,
    /// SHA-256 over the canonical request encoding that produced `event`.
    pub request_hash: [u8; 32],
    /// The result returned for that request (accepted or rejected).
    pub result: wire::CommandResult,
}

/// A batch to append. `post_state` is the document *after* the batch — the
/// caller has just applied it through the reducer; the store only needs it
/// if a snapshot threshold trips. Storage never computes document state
/// itself and never depends on the reducer (CONTRACTS graph:
/// `storage -> model, protocol`).
#[derive(Clone, Debug)]
pub struct AppendBatch {
    /// Diagram to append to.
    pub diagram_id: DiagramId,
    /// Head revision the caller built on. Optimistic concurrency: the
    /// transaction commits only if the stored head still equals this.
    pub expected_head: u64,
    /// Accepted events, revisions `expected_head + 1..` contiguous and in
    /// order.
    pub entries: Vec<AcceptedEvent>,
    /// Document state after the batch (for a snapshot that may trip).
    pub post_state: Diagram,
}

/// A submission that may be a redelivery (remote commit echo, retry after
/// a crash). `receive` dedupes it by receipt before anything else.
#[derive(Clone, Debug)]
pub struct ReceiveBatch {
    /// Diagram to append to.
    pub diagram_id: DiagramId,
    /// Head revision the submitter built on (only consulted for fresh
    /// batches; a full duplicate short-circuits with its receipts).
    pub expected_head: u64,
    /// Accepted events, contiguous from `expected_head + 1`.
    pub entries: Vec<AcceptedEvent>,
    /// Document state after the batch (for a snapshot that may trip).
    pub post_state: Diagram,
}

/// What an accepted `append`/`receive` did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendOutcome {
    /// New head revision after the transaction.
    pub head_revision: u64,
    /// How many event rows were written.
    pub events_written: u64,
    /// Present when the append crossed a snapshot threshold and the store
    /// compacted in the same transaction.
    pub snapshot: Option<SnapshotTaken>,
}

/// A snapshot that was written and the event rows pruned with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotTaken {
    /// The new `snapshot_revision` (== head at compaction time).
    pub revision: u64,
    /// Event rows deleted (all contiguous rows ≤ `revision`).
    pub pruned_events: u64,
    /// Encoded snapshot blob size.
    pub blob_len: usize,
}

/// What `receive` did with a remote submission.
#[derive(Clone, Debug, PartialEq)]
pub enum ReceiveOutcome {
    /// The batch was new and is now committed (same transaction semantics
    /// as `append`: events + receipts + head update, snapshot on threshold).
    Applied(AppendOutcome),
    /// Every command in the batch was already recorded; the recorded
    /// receipts are returned and nothing was rewritten (idempotent
    /// redelivery — Spec §12 "dedupe receipt persists independently of
    /// compacted event history").
    Duplicate(Vec<ReceiptRecord>),
}

/// A head/log disagreement repaired during `open`: a torn write either
/// lost trailing rows (log shorter than head) or the head update while
/// events survived (log longer than head). The head is rolled to the last
/// contiguous, validated event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Repair {
    /// Head revision the store was rolled back to (the last contiguous,
    /// valid event).
    pub rolled_back_to: u64,
    /// How many rows the damaged store appeared to have beyond that point.
    pub lost_event_count: u64,
}

/// Everything an editor needs to resume work on a diagram.
#[derive(Clone, Debug)]
pub struct OpenedDiagram {
    /// The diagram row (post-repair head, if a repair happened).
    pub record: DiagramRecord,
    /// The decoded, hash-verified snapshot.
    pub snapshot: SnapshotRecord,
    /// Snapshot + every replayed event: the document to open.
    pub document: Diagram,
    /// How many events were replayed on top of the snapshot.
    pub replayed_events: u64,
    /// Present when open found a truncated tail and repaired it (after
    /// cutting a backup). Absent on a clean open.
    pub repair: Option<Repair>,
}

/// Backup metadata from the rolling ring.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackupInfo {
    /// Ring slot, 1 = newest.
    pub seq: u32,
    /// When the backup was cut (injected clock, millis).
    pub taken_at_millis: u64,
    /// File path for the SQLite backend; `None` for the in-memory ring.
    pub path: Option<std::path::PathBuf>,
}

/// Snapshot bookkeeping for a diagram: how much backlog sits between the
/// snapshot and the head, against the store's [`crate::SnapshotPolicy`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SnapshotState {
    /// Current snapshot revision.
    pub snapshot_revision: u64,
    /// Current head revision.
    pub head_revision: u64,
    /// `head_revision - snapshot_revision`.
    pub events_since_snapshot: u64,
    /// Encoded bytes of the event rows after the snapshot.
    pub event_bytes_since_snapshot: u64,
}

impl SnapshotState {
    /// Whether the next append will trip the policy's compaction trigger.
    #[must_use]
    pub fn would_trigger(&self, policy: &crate::policy::SnapshotPolicy) -> bool {
        policy.should_snapshot(self.events_since_snapshot, self.event_bytes_since_snapshot)
    }

    /// Bookkeeping for a row at `head_revision` / `snapshot_revision`. A row
    /// whose snapshot sits beyond its head is corrupt, and is reported as
    /// that rather than wrapping the backlog around.
    pub(crate) fn from_revisions(
        head_revision: u64,
        snapshot_revision: u64,
        event_bytes_since_snapshot: u64,
        diagram: DiagramId,
    ) -> Result<Self> {
        Ok(Self {
            snapshot_revision,
            head_revision,
            events_since_snapshot: events_since_snapshot(
                head_revision,
                snapshot_revision,
                diagram,
            )?,
            event_bytes_since_snapshot,
        })
    }
}

/// `head_revision - snapshot_revision` for a stored diagram row.
///
/// Nothing this crate writes can put a snapshot beyond its head, so a row
/// that says so is corrupt. Both revisions are read from storage, which is
/// exactly where a subtraction must not be trusted: name the corrupt row
/// instead of wrapping around (release) or panicking (debug).
pub(crate) fn events_since_snapshot(
    head_revision: u64,
    snapshot_revision: u64,
    diagram: DiagramId,
) -> Result<u64> {
    head_revision
        .checked_sub(snapshot_revision)
        .ok_or_else(|| StorageError::Corrupt {
            diagram,
            reason: format!(
                "snapshot_revision {snapshot_revision} is beyond head_revision {head_revision}"
            ),
            backup: None,
        })
}

/// This user's mapping of a diagram's sources to local connection
/// references (Spec §8: "store connection mapping in private SQLLY
/// settings"; Spec §12: "store local view and per-user source connection
/// mapping separately").
///
/// A `connection_ref` names a credential in the host's own sidecar store —
/// it is a reference, never a secret, and nothing here may hold a password
/// or token. The mapping is local to one user and machine: it lives beside
/// the diagram rather than inside the portable document, never travels in
/// an exported file, and is deleted with the diagram.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SourceConnectionMapping {
    /// One entry per mapped source, in `SourceId` order.
    pub connections: BTreeMap<SourceId, String>,
}

impl SourceConnectionMapping {
    /// A mapping with no entries.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// The connection reference recorded for `source`, if any.
    #[must_use]
    pub fn get(&self, source: SourceId) -> Option<&str> {
        self.connections.get(&source).map(String::as_str)
    }

    /// Record `connection_ref` for `source`, replacing any earlier one.
    pub fn insert(
        &mut self,
        source: SourceId,
        connection_ref: impl Into<String>,
    ) -> Option<String> {
        self.connections.insert(source, connection_ref.into())
    }

    /// Drop the entry for `source`, returning the reference it held.
    pub fn remove(&mut self, source: SourceId) -> Option<String> {
        self.connections.remove(&source)
    }

    /// How many sources are mapped.
    #[must_use]
    pub fn len(&self) -> usize {
        self.connections.len()
    }

    /// Whether no source is mapped.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.connections.is_empty()
    }

    /// Mapped sources and their references, in `SourceId` order.
    pub fn iter(&self) -> impl Iterator<Item = (SourceId, &str)> {
        self.connections
            .iter()
            .map(|(source, connection_ref)| (*source, connection_ref.as_str()))
    }
}

impl FromIterator<(SourceId, String)> for SourceConnectionMapping {
    fn from_iter<I: IntoIterator<Item = (SourceId, String)>>(entries: I) -> Self {
        Self {
            connections: entries.into_iter().collect(),
        }
    }
}

/// Shape check a mapping must pass before any I/O: a connection reference
/// names something, so it is never the empty string. (Dropping an entry
/// removes a mapping; an empty reference would only be a way to store one
/// that resolves to nothing.)
pub(crate) fn validate_source_connections(mapping: &SourceConnectionMapping) -> Result<()> {
    for (source, connection_ref) in &mapping.connections {
        if connection_ref.is_empty() {
            return Err(StorageError::Invalid(format!(
                "source {source} is mapped to an empty connection reference"
            )));
        }
    }
    Ok(())
}

/// Model validation as a storage gate: a document with an Error-severity
/// diagnostic is refused as `Invalid`. (`create` and `rename` apply it so
/// the store never holds a snapshot that `open` would then have to report
/// as corrupt.)
pub(crate) fn reject_invalid_document(id: &DiagramId, document: &Diagram) -> Result<()> {
    let errors: Vec<String> = sqlly_diagram_model::validation::validate(document)
        .iter()
        .filter(|d| d.severity == sqlly_diagram_model::validation::Severity::Error)
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(StorageError::Invalid(format!(
            "document {id} fails model validation: {}",
            errors.join("; ")
        )))
    }
}

/// Validate a diagram about to be created and encode its revision-0
/// snapshot. The document must belong to the record, pass model validation
/// and start at head 0.
pub(crate) fn encode_new_diagram(
    record: &DiagramRecord,
    initial_document: &Diagram,
) -> Result<Vec<u8>> {
    if initial_document.id != record.id {
        return Err(StorageError::Invalid(
            "initial document id does not match the diagram record".to_owned(),
        ));
    }
    reject_invalid_document(&record.id, initial_document)?;
    if record.head_revision != 0 || record.snapshot_revision != 0 {
        return Err(StorageError::Invalid(
            "a new diagram starts at head 0 with a revision-0 snapshot".to_owned(),
        ));
    }
    encoding::encode_document(initial_document)
}

/// The document a clone of `source` is created from (Spec §2 F23): the
/// source's head state under its new identity and name.
///
/// With `fresh_ids`, every internal ID is re-derived under the clone's own
/// id, which doubles as the UUIDv5 namespace — a pure function of the
/// source's IDs and `new_id`, so the same clone is reproduced on every
/// target and no two clones of one source share an identity. Without it the
/// internal IDs are copied verbatim.
pub(crate) fn cloned_document(
    source: &Diagram,
    new_id: DiagramId,
    new_name: &str,
    fresh_ids: bool,
) -> Diagram {
    let mut document = if fresh_ids {
        source.with_fresh_identity(new_id, new_id.as_uuid())
    } else {
        let mut copy = source.clone();
        copy.id = new_id;
        copy
    };
    document.name = new_name.to_owned();
    document
}

/// The connection mapping a clone of a diagram carries: the source's
/// entries, moved onto the clone's fresh source IDs when the clone re-derived
/// them. It mirrors the model's rule for `Diagram::with_fresh_identity` —
/// each fresh ID is UUIDv5 of the old ID's 16 bytes under the clone's
/// namespace — so an entry lands on the clone's own source rather than
/// pointing back into the original.
pub(crate) fn cloned_source_connections(
    mapping: &SourceConnectionMapping,
    new_id: DiagramId,
    fresh_ids: bool,
) -> SourceConnectionMapping {
    if !fresh_ids {
        return mapping.clone();
    }
    let namespace = new_id.as_uuid();
    mapping
        .iter()
        .map(|(old, connection_ref)| {
            (
                SourceId::from(uuid::Uuid::new_v5(&namespace, old.as_uuid().as_bytes())),
                connection_ref.to_owned(),
            )
        })
        .collect()
}

/// The row a clone is created with: a fresh head-0 record whose name and
/// dialect come from the cloned document.
pub(crate) fn cloned_record(new_id: DiagramId, document: &Diagram) -> DiagramRecord {
    DiagramRecord {
        id: new_id,
        name: document.name.clone(),
        dialect: document.dialect,
        head_revision: 0,
        snapshot_revision: 0,
        format_version: document.format_version,
        updated_at_millis: 0,
    }
}

impl ReceiptRecord {
    /// The command result's revision, when accepted.
    #[must_use]
    pub fn accepted_revision(&self) -> Option<u64> {
        match &self.result.result {
            Some(sqlly_diagram_protocol::wire::command_result::Result::Accepted(_)) => {
                Some(self.result.revision)
            }
            _ => None,
        }
    }
}

impl AcceptedEvent {
    /// The event's actor, decoded and length-checked.
    pub(crate) fn actor(&self) -> Result<ActorId> {
        sqlly_diagram_protocol::uuid::uuid_from_bytes(&self.event.actor_id, "actor_id")
            .map(ActorId::from)
            .map_err(|e| StorageError::Invalid(format!("event actor_id is malformed: {e}")))
    }

    /// The event's command id, decoded and length-checked.
    pub(crate) fn command(&self) -> Result<CommandId> {
        sqlly_diagram_protocol::uuid::uuid_from_bytes(&self.event.command_id, "command_id")
            .map(CommandId::from)
            .map_err(|e| StorageError::Invalid(format!("event command_id is malformed: {e}")))
    }
}

/// Internal helper shared by both backends: the checks that need no storage
/// at all, and so run before anything is locked, read or encoded — the batch
/// carries an event, and the post-batch document belongs to the diagram it
/// is appended to.
pub(crate) fn validate_batch_target(
    diagram_id: DiagramId,
    entries: &[AcceptedEvent],
    post_state: &Diagram,
) -> Result<()> {
    if entries.is_empty() {
        return Err(StorageError::Invalid(
            "a batch must carry at least one event".to_owned(),
        ));
    }
    if post_state.id != diagram_id {
        return Err(StorageError::Invalid(
            "post-state document id does not match the diagram".to_owned(),
        ));
    }
    Ok(())
}

/// Internal helper shared by both backends: validate one batch's shape using
/// pre-decoded `(ActorId, CommandId)` keys to avoid re-parsing UUID bytes.
pub(crate) fn validate_batch_shape_with_keys(
    expected_head: u64,
    entries: &[(ActorId, CommandId, &AcceptedEvent)],
) -> Result<()> {
    use crate::error::StorageError;
    if entries.is_empty() {
        return Err(StorageError::Invalid(
            "a batch must carry at least one event".to_owned(),
        ));
    }
    if entries.len() <= 8 {
        let mut seen: Vec<(ActorId, CommandId)> = Vec::with_capacity(entries.len());
        for &(actor, command, _) in entries {
            let pair = (actor, command);
            if seen.contains(&pair) {
                return Err(StorageError::Invalid(format!(
                    "command {command} from actor {actor} appears twice in one batch",
                )));
            }
            seen.push(pair);
        }
    } else {
        let mut seen = std::collections::HashSet::with_capacity(entries.len());
        for &(actor, command, _) in entries {
            if !seen.insert((actor, command)) {
                return Err(StorageError::Invalid(format!(
                    "command {command} from actor {actor} appears twice in one batch",
                )));
            }
        }
    }
    for (offset, &(_, _, entry)) in entries.iter().enumerate() {
        let expected_revision = expected_head + 1 + offset as u64;
        if entry.event.revision != expected_revision {
            return Err(StorageError::Invalid(format!(
                "event at offset {offset} has revision {}, expected {expected_revision} (contiguous from head {})",
                entry.event.revision, expected_head
            )));
        }
        if entry.result.command_id.as_slice() != entry.event.command_id.as_slice() {
            return Err(StorageError::Invalid(
                "receipt result names a different command than its event".to_owned(),
            ));
        }
        if let Some(sqlly_diagram_protocol::wire::command_result::Result::Accepted(_)) =
            &entry.result.result
            && entry.result.revision != entry.event.revision
        {
            return Err(StorageError::Invalid(format!(
                "accepted receipt names revision {} but the event commits revision {}",
                entry.result.revision, entry.event.revision
            )));
        }
    }
    Ok(())
}
