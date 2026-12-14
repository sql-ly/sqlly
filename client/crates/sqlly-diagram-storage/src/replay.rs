//! Replay-on-open: the shared open algorithm both backends run over their
//! raw rows, plus the pluggable validator hosts wire to the engine reducer.

use crate::encoding;
use crate::error::{Result, StorageError};
use crate::records::{DiagramRecord, Repair, SnapshotRecord};
use sqlly_diagram_model::document::Diagram;
use sqlly_diagram_model::ids::{ActorId, CommandId, DiagramId};
use sqlly_diagram_model::validation::{self, Severity};
use sqlly_diagram_protocol::wire;

/// Semantic re-validation of replayed events, wired by the host.
///
/// The CONTRACTS graph pins this crate to `model + protocol`; the reducer
/// lives in `sqlly-diagram-engine`, so semantic replay enters through this
/// trait: the host (which already depends on the engine) supplies an
/// implementation that applies `event.operations` to `state` with the real
/// reducer. Open then guarantees Spec §12's "replayed events must
/// re-validate or open fails" at full strength.
///
/// The default [`Structural`] validator does everything storage can do
/// without the reducer: decode, oneof/enum rejection, contiguity and
/// row-column agreement. Implementations must be deterministic and must not
/// touch I/O, the clock, or RNG.
pub trait ReplayValidator: Send + Sync {
    /// Apply `event` to `state` and return the post-event state, or fail
    /// with [`StorageError::Corrupt`] if the event no longer fits the
    /// document (Spec §12: corruption is surfaced, not papered over).
    fn validate_event(&self, state: &Diagram, event: &wire::CommittedBatch) -> Result<Diagram>;

    /// Apply `event` to `state` in place, avoiding full-document clones across
    /// multi-event replay. Defaults to delegating to [`Self::validate_event`].
    fn validate_event_in_place(
        &self,
        state: &mut Diagram,
        event: &wire::CommittedBatch,
    ) -> Result<()> {
        *state = self.validate_event(state, event)?;
        Ok(())
    }

    /// Whether applying an event can mutate `state`. Validators that leave the
    /// document untouched (such as [`Structural`]) can return `false` so
    /// replay skips redundant post-replay model validation passes.
    fn mutates_state(&self) -> bool {
        true
    }
}

/// Storage-only structural validation (the default).
#[derive(Clone, Copy, Debug, Default)]
pub struct Structural;

impl ReplayValidator for Structural {
    fn validate_event(&self, state: &Diagram, _event: &wire::CommittedBatch) -> Result<Diagram> {
        Ok(state.clone())
    }

    fn validate_event_in_place(
        &self,
        _state: &mut Diagram,
        _event: &wire::CommittedBatch,
    ) -> Result<()> {
        Ok(())
    }

    fn mutates_state(&self) -> bool {
        false
    }
}

/// Raw rows a backend hands to [`open_core`].
pub(crate) struct OpenRows {
    /// The `diagram` row as stored (head as the store last wrote it).
    pub record: DiagramRecord,
    /// The `snapshot` blob.
    pub snapshot_blob: Vec<u8>,
    /// The `snapshot_hash` column as stored.
    pub snapshot_hash: [u8; 32],
    /// Event rows with `revision > snapshot_revision`, ascending. Each
    /// carries its decoded-length blob and the row's own actor/command
    /// columns for agreement checks.
    pub event_rows: Vec<EventRow>,
}

/// One raw `diagram_event` row.
pub(crate) struct EventRow {
    /// Row revision.
    pub revision: u64,
    /// Row `actor_id` column.
    pub actor_id: ActorId,
    /// Row `command_id` column.
    pub command_id: CommandId,
    /// Row `event` blob.
    pub event_blob: Vec<u8>,
}

/// The outcome of [`open_core`]: everything but the repair write-back,
/// which the backend performs in its own transaction when
/// [`OpenPlan::repair`] is set (delete rows beyond the rolled-back head).
pub(crate) struct OpenPlan {
    /// Diagram record with the post-repair head already applied.
    pub record: DiagramRecord,
    /// Hash-verified, decoded snapshot.
    pub snapshot: SnapshotRecord,
    /// Document after replay.
    pub document: Diagram,
    /// Events replayed on top of the snapshot.
    pub replayed: u64,
    /// Set when the log's tail was truncated: roll the head back to this
    /// revision and delete any rows beyond it (defensive; the tail case has
    /// none).
    pub repair: Option<Repair>,
}

/// Run the shared open algorithm over raw rows.
///
/// Order of checks (Spec §12): row revisions → snapshot hash → snapshot
/// decode + model validation → event contiguity → per-event decode, row
/// agreement and re-validation → tail-truncation repair decision.
/// Non-tail corruption fails with [`StorageError::Corrupt`]; a clean tail
/// truncation becomes a repair the backend commits after cutting a backup.
pub(crate) fn open_core(
    diagram_id: DiagramId,
    rows: OpenRows,
    validator: &dyn ReplayValidator,
) -> Result<OpenPlan> {
    // 0. The row must describe a possible store. Every write moves the head
    //    before (or with) the snapshot, so a snapshot beyond the head did not
    //    come from a torn write and must not reach the repair decision: read
    //    on, "the log is longer than the head" would forward-repair the head
    //    up to a revision nothing ever committed.
    crate::records::events_since_snapshot(
        rows.record.head_revision,
        rows.record.snapshot_revision,
        diagram_id,
    )?;

    // 1. Snapshot integrity: the stored hash must match the stored bytes.
    let actual_hash = encoding::snapshot_hash(&rows.snapshot_blob);
    if actual_hash != rows.snapshot_hash {
        return Err(StorageError::Corrupt {
            diagram: diagram_id,
            reason: "snapshot hash does not match the stored bytes".to_owned(),
            backup: None,
        });
    }

    // 2. Snapshot decode + model-level validation.
    let mut document = encoding::decode_document(diagram_id, &rows.snapshot_blob)?;
    reject_invalid(&diagram_id, &document, "snapshot")?;
    if document.id != diagram_id {
        return Err(StorageError::Corrupt {
            diagram: diagram_id,
            reason: "snapshot document carries a foreign id".to_owned(),
            backup: None,
        });
    }

    let snapshot = SnapshotRecord {
        revision: rows.record.snapshot_revision,
        blob_len: rows.snapshot_blob.len(),
        blob_hash: rows.snapshot_hash,
        document: document.clone(),
    };

    // 3. Replay: contiguous revisions, each re-validated.
    let mut expected = rows.record.snapshot_revision + 1;
    let mut replayed = 0_u64;
    for row in &rows.event_rows {
        if row.revision != expected {
            if row.revision > expected {
                // A hole mid-log cannot come from a torn transaction
                // (transactions are atomic); refuse to guess around it.
                return Err(StorageError::Corrupt {
                    diagram: diagram_id,
                    reason: format!(
                        "event log has a hole: revision {expected} is missing but later rows exist"
                    ),
                    backup: None,
                });
            }
            return Err(StorageError::Corrupt {
                diagram: diagram_id,
                reason: format!(
                    "event log rewinds: revision {expected} precedes an already-read row {}",
                    row.revision
                ),
                backup: None,
            });
        }

        let event =
            encoding::decode_event(&row.event_blob).map_err(|e| corrupt_at(diagram_id, e))?;
        if event.revision != row.revision {
            return Err(StorageError::Corrupt {
                diagram: diagram_id,
                reason: format!(
                    "event blob claims revision {} but its row says {}",
                    event.revision, row.revision
                ),
                backup: None,
            });
        }
        let event_command = command_id_of(diagram_id, &event)?;
        let event_actor = actor_id_of(diagram_id, &event)?;
        if event_command != row.command_id || event_actor != row.actor_id {
            let row_revision = row.revision;
            return Err(StorageError::Corrupt {
                diagram: diagram_id,
                reason: format!(
                    "event row at revision {row_revision} disagrees with its blob's actor/command"
                ),
                backup: None,
            });
        }

        validator
            .validate_event_in_place(&mut document, &event)
            .map_err(|e| corrupt_at(diagram_id, e))?;
        replayed += 1;
        expected += 1;
    }

    if replayed > 0 && validator.mutates_state() {
        reject_invalid(&diagram_id, &document, "replayed document")?;
    }

    // 4. Head repair: a torn write can lose trailing rows (log stops below
    // the head) or lose the head update while events survived (rows run
    // past the head). Either way the head and the log disagree; roll the
    // head to the last contiguous, validated event after cutting a backup
    // (the backend commits the repair).
    let last_contiguous = expected - 1;
    let mut record = rows.record.clone();
    if last_contiguous != rows.record.head_revision {
        record.head_revision = last_contiguous;
        return Ok(OpenPlan {
            record,
            snapshot,
            document,
            replayed,
            repair: Some(Repair {
                rolled_back_to: last_contiguous,
                lost_event_count: rows.record.head_revision.saturating_sub(last_contiguous),
            }),
        });
    }

    Ok(OpenPlan {
        record,
        snapshot,
        document,
        replayed,
        repair: None,
    })
}

/// Establish that `document` is the state at the diagram's current head and
/// return `(head_revision, encoded_blob, blob_hash)` so callers can persist
/// the snapshot without re-serializing or re-hashing `document`.
pub(crate) fn verify_head_document_and_encode(
    repo: &dyn crate::traits::DiagramRepository,
    id: DiagramId,
    document: &Diagram,
) -> Result<(u64, Vec<u8>, [u8; 32])> {
    if document.id != id {
        return Err(StorageError::Invalid(
            "document id does not match the diagram being snapshotted".to_owned(),
        ));
    }
    let blob = encoding::encode_document(document)?;
    let hash = encoding::snapshot_hash(&blob);
    let opened = repo.open(id)?;
    let matches = if opened.replayed_events == 0 && hash == opened.snapshot.blob_hash {
        true
    } else {
        hash == sqlly_diagram_model::canonical_hash(&opened.document)
    };
    if !matches {
        return Err(StorageError::Invalid(
            "document does not match the replayed state at the current head".to_owned(),
        ));
    }
    Ok((opened.record.head_revision, blob, hash))
}

/// The rename flow both backends run (Spec §2 F01): replay the diagram to
/// its head, give the document its new name, validate it, and hand it to
/// `persist` together with the head revision it was replayed at. `persist`
/// writes it as the snapshot at that revision and returns the stored row.
///
/// The name is part of the canonical document, so the rename is a document
/// write and goes through the same compaction path a forced snapshot does
/// (see `DiagramRepository::rename`). Renaming to the current name is a
/// no-op: nothing is rewritten and no backup is spent.
pub(crate) fn rename_document(
    repo: &dyn crate::traits::DiagramRepository,
    id: DiagramId,
    new_name: &str,
    persist: impl FnOnce(&Diagram, u64) -> Result<DiagramRecord>,
) -> Result<DiagramRecord> {
    let opened = repo.open(id)?;
    let head = opened.record.head_revision;
    if opened.document.name == new_name {
        return Ok(opened.record);
    }
    let mut document = opened.document;
    document.name = new_name.to_owned();
    // The same gate `create` applies: a name the model rejects must not
    // reach the snapshot, where it would fail validation on every later
    // open.
    crate::records::reject_invalid_document(&id, &document)?;
    persist(&document, head)
}

/// Error-severity diagnostics in a stored document are corruption, not
/// warnings: the store hands the editor a document it would itself flag.
fn reject_invalid(diagram_id: &DiagramId, document: &Diagram, what: &str) -> Result<()> {
    let diagnostics = validation::validate(document);
    let errors: Vec<String> = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| format!("{}: {}", d.code, d.message))
        .collect();
    if errors.is_empty() {
        Ok(())
    } else {
        Err(StorageError::Corrupt {
            diagram: *diagram_id,
            reason: format!("{what} fails model validation: {}", errors.join("; ")),
            backup: None,
        })
    }
}

fn corrupt_at(diagram_id: DiagramId, err: StorageError) -> StorageError {
    match err {
        // Keep already-attributed corruption as-is; re-wrap generic errors.
        StorageError::Corrupt {
            diagram: _,
            reason,
            backup: _,
        } => StorageError::Corrupt {
            diagram: diagram_id,
            reason,
            backup: None,
        },
        other => StorageError::Corrupt {
            diagram: diagram_id,
            reason: other.to_string(),
            backup: None,
        },
    }
}

fn command_id_of(diagram_id: DiagramId, event: &wire::CommittedBatch) -> Result<CommandId> {
    sqlly_diagram_protocol::uuid::uuid_from_bytes(&event.command_id, "command_id")
        .map(CommandId::from)
        .map_err(|e| StorageError::Corrupt {
            diagram: diagram_id,
            reason: format!("event command_id is malformed: {e}"),
            backup: None,
        })
}

fn actor_id_of(diagram_id: DiagramId, event: &wire::CommittedBatch) -> Result<ActorId> {
    sqlly_diagram_protocol::uuid::uuid_from_bytes(&event.actor_id, "actor_id")
        .map(ActorId::from)
        .map_err(|e| StorageError::Corrupt {
            diagram: diagram_id,
            reason: format!("event actor_id is malformed: {e}"),
            backup: None,
        })
}
