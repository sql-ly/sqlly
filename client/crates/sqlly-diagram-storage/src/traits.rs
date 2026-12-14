//! The repository trait: one storage contract, two implementations
//! (memory everywhere, SQLite behind the `sqlite` feature).

use crate::error::Result;
use crate::records::{
    AppendBatch, AppendOutcome, BackupInfo, DiagramRecord, DiagramSummary, OpenedDiagram,
    ReceiptKey, ReceiptRecord, ReceiveBatch, ReceiveOutcome, SnapshotRecord, SnapshotState,
    SourceConnectionMapping,
};
use sqlly_diagram_model::document::Diagram;
use sqlly_diagram_model::ids::DiagramId;

/// Local diagram persistence (Spec §12).
///
/// One contract, two implementations:
///
/// * [`crate::MemoryRepository`] — in-memory, available on every target
///   including `wasm32-unknown-unknown`.
/// * [`crate::SqliteRepository`] — SQLite behind the `sqlite` feature
///   (native only).
///
/// Both give the same semantics: transaction-per-batch with head-revision
/// compare, receipt-based dedupe that survives compaction, snapshot
/// compaction at the configured thresholds, replay validation on open and a
/// rolling backup ring.
///
/// All methods are synchronous by design: the engine/room layer is
/// runtime-neutral, and native hosts wrap the repository in their own actor
/// or thread. Implementations are `Send + Sync` and internally locked, so
/// one instance can be shared; concurrent writers race on the
/// head-revision compare exactly like two processes would.
///
/// Timestamps come from the injected [`crate::Clock`]; no method blocks on
/// I/O beyond the store itself; no credential material is ever accepted or
/// stored. Which local connection a source refers to is kept as a
/// [`SourceConnectionMapping`] beside the diagram — a reference into the
/// host's credential store, never a secret.
pub trait DiagramRepository: Send + Sync {
    /// Create a diagram row with an initial snapshot at revision 0.
    ///
    /// The document's id field must equal `record.id`. Fails with
    /// [`StorageError::Invalid`] if a row with that id already exists.
    fn create(&self, record: DiagramRecord, initial_document: &Diagram) -> Result<DiagramRecord>;

    /// Open a diagram: verify the snapshot hash, decode it, replay and
    /// re-validate every event after the snapshot, and roll a truncated
    /// tail back (after cutting a backup) if the log lost rows.
    ///
    /// Corruption that is not a clean tail truncation (snapshot hash
    /// mismatch, undecodable event, hole mid-log, failed integrity check)
    /// fails with [`StorageError::Corrupt`], naming the newest backup; the
    /// damaged store is never rewritten on that path.
    fn open(&self, id: DiagramId) -> Result<OpenedDiagram>;

    /// Append an accepted batch as the originating writer: events, receipts
    /// and the head update in one transaction, guarded by the head-revision
    /// compare. Duplicate `(actor, command)` keys fail with
    /// [`StorageError::DuplicateCommand`] (use `receive` for idempotent
    /// redelivery); a command stays a duplicate after compaction has pruned
    /// its event row, because the receipt outlives it.
    fn append(&self, batch: AppendBatch) -> Result<AppendOutcome>;

    /// Append a submission that may be a redelivery (remote commit echo,
    /// retry after a crash): if every command in the batch already has a
    /// receipt, returns [`ReceiveOutcome::Duplicate`] with the recorded
    /// receipts and writes nothing; a *partial* duplicate is
    /// [`StorageError::PartialReceive`] — ambiguous, never silently
    /// reapplied (Spec §12).
    ///
    /// A duplicate is only a duplicate when it is the same request: a
    /// redelivery whose `request_hash` differs from the one recorded for
    /// its `(actor, command)` fails with
    /// [`StorageError::ReceiptHashMismatch`].
    fn receive(&self, batch: ReceiveBatch) -> Result<ReceiveOutcome>;

    /// Load just the snapshot row: the hash-verified, decoded document at
    /// `snapshot_revision`.
    fn load_snapshot(&self, id: DiagramId) -> Result<SnapshotRecord>;

    /// Snapshot bookkeeping: revisions and the backlog since the last
    /// compaction, against the store's [`crate::SnapshotPolicy`].
    fn snapshot_state(&self, id: DiagramId) -> Result<SnapshotState>;

    /// Force a snapshot of `document` now (debounced close-time compaction,
    /// manual "compact now", or a policy change). Prunes every contiguous
    /// event row ≤ the new snapshot revision in the same transaction.
    /// `document` must equal the replayed state at the current head.
    ///
    /// That is checked against the head as it is when the write lands, not
    /// only when the document was replayed: if another writer moved the
    /// diagram in between, the call fails with
    /// [`StorageError::HeadConflict`] and writes nothing — re-open and
    /// retry. Writing a stale snapshot over a newer one would prune events
    /// only the newer snapshot covered.
    fn snapshot_now(&self, id: DiagramId, document: &Diagram) -> Result<SnapshotRecord>;

    /// Rename a diagram in the library (Spec §2 F01) and return the
    /// updated row.
    ///
    /// A diagram's name is stored twice: the `diagram.name` column the
    /// open-diagram picker lists, and the `name` inside the canonical
    /// document. This keeps the two equal. The column mirrors the document
    /// on every write (a `RenameDiagram` command committed through
    /// `append` or `receive` updates it), so a rename that touched only the
    /// column would be undone by the next edit; the rename is therefore
    /// written as the stored document itself.
    ///
    /// That is a compaction, not a command: the head is replayed, the
    /// renamed document becomes the snapshot at the current head, and the
    /// event rows it absorbs are pruned (a backup is cut first, as for any
    /// compaction). No event is written and no revision changes, which also
    /// leaves no event whose recorded state hash predates the new name. A
    /// rename that other participants must replay is a `RenameDiagram`
    /// command — use this for a diagram that is not being edited in a
    /// shared session.
    ///
    /// Renaming to the name the document already has changes nothing and
    /// returns the row as it is. Fails with [`StorageError::Invalid`] for a
    /// name the model rejects (longer than its name limit),
    /// [`StorageError::UnknownDiagram`] if the diagram is not stored, and
    /// [`StorageError::HeadConflict`] if it changed while being renamed
    /// (retry).
    fn rename(&self, id: DiagramId, new_name: &str) -> Result<DiagramRecord>;

    /// Duplicate `source_id` as a new diagram with an identity of its own
    /// (Spec §2 F23: "clone with new diagram identity") and return its row.
    ///
    /// The clone starts at head 0: its revision-0 snapshot is the source's
    /// state at its current head, so content, layout and sources are copied
    /// and history is not. `new_name` becomes both the library name and the
    /// clone's document name. The source's per-user connection mapping is
    /// copied as well; its personal view state is not.
    ///
    /// The new identity is the caller's to choose — this crate draws no
    /// randomness, so the same call reproduces the same clone on every
    /// target, WASM included. `new_id` is the clone's `DiagramId`. With
    /// `fresh_ids`, every source, schema, entity, column, constraint, index,
    /// relationship, type, area and note gets a new ID as well, derived as
    /// UUIDv5 of the old one under the clone's own id (the rule of
    /// [`sqlly_diagram_model::document::Diagram::with_fresh_identity`]), so
    /// nothing in the clone shares an identity with the source; without it
    /// the internal IDs are copied verbatim.
    ///
    /// Fails with [`StorageError::Invalid`] if `new_id` equals `source_id`
    /// or is already stored, and [`StorageError::UnknownDiagram`] if the
    /// source is not stored. The clone and its connection mapping are
    /// written in one transaction.
    fn clone_diagram_with_id(
        &self,
        source_id: DiagramId,
        new_id: DiagramId,
        new_name: &str,
        fresh_ids: bool,
    ) -> Result<DiagramRecord>;

    /// Receipt check: the recorded receipt for a `(diagram, actor, command)`
    /// triple, if any. Receipts survive snapshot compaction.
    fn receipt(&self, key: ReceiptKey) -> Result<Option<ReceiptRecord>>;

    /// The stored personal view state, if any. Local-only, never canonical.
    fn load_view_state(
        &self,
        id: DiagramId,
    ) -> Result<Option<sqlly_diagram_model::view::PersonalView>>;

    /// Store (upsert) the personal view state. Debounce freely; this is
    /// explicitly the write Spec §12 allows to lag.
    fn save_view_state(
        &self,
        id: DiagramId,
        view: &sqlly_diagram_model::view::PersonalView,
    ) -> Result<()>;

    /// Delete the personal view state (defaults restored). Deleting for an
    /// unknown diagram is not an error.
    fn delete_view_state(&self, id: DiagramId) -> Result<()>;

    /// This user's mapping of a diagram's sources to local connections
    /// (Spec §8, §12), or `None` when nothing is stored for it.
    ///
    /// The mapping lives beside the diagram, not inside the portable
    /// document: it is this machine's answer to "which saved connection
    /// does this source refer to", it never travels in an exported file,
    /// and it is deleted with the diagram. Each entry is a reference into
    /// the host's credential store — a reference, never a secret.
    fn load_source_connections(&self, id: DiagramId) -> Result<Option<SourceConnectionMapping>>;

    /// Replace this user's source connection mapping for a diagram.
    ///
    /// The whole mapping is swapped in one transaction: an entry absent
    /// from `mapping` is removed, so saving an empty mapping clears it.
    /// Fails with [`StorageError::Invalid`] for an empty connection
    /// reference, before anything is written, and
    /// [`StorageError::UnknownDiagram`] if the diagram is not stored.
    fn save_source_connections(
        &self,
        id: DiagramId,
        mapping: &SourceConnectionMapping,
    ) -> Result<()>;

    /// List stored diagrams (open-diagram picker), ordered by last update.
    fn list(&self) -> Result<Vec<DiagramSummary>>;

    /// Delete a diagram and everything hanging off it (events, receipts,
    /// view state and connection mapping — the spec's `ON DELETE CASCADE`).
    fn delete(&self, id: DiagramId) -> Result<()>;

    /// The rolling backup ring, newest first.
    fn backups(&self) -> Result<Vec<BackupInfo>>;

    /// The diagram row without reading the snapshot payload.
    fn record(&self, id: DiagramId) -> Result<DiagramRecord>;
}
