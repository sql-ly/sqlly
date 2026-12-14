//! SQLite adapter (Spec §12), behind the `sqlite` feature — native only.
//!
//! The schema is the spec's, verbatim: four tables plus the per-user
//! `diagram_source_connection` sidecar, migration on open tracked by
//! `PRAGMA user_version`, WAL journaling where the filesystem supports it,
//! foreign keys on, one `BEGIN IMMEDIATE` transaction per accepted batch
//! (dedupe check + events + receipts + head update + snapshot compaction
//! when the policy trips), receipt dedupe on
//! `(diagram, actor, command)`, replay validation on open and a rolling
//! `VACUUM INTO` backup ring cut before open-repair and compaction.

use crate::clock::Clock;
use crate::encoding;
use crate::error::{Result, StorageError};
use crate::policy::{BackupPolicy, SnapshotPolicy};
use crate::records::{
    AcceptedEvent, AppendOutcome, BackupInfo, DiagramRecord, DiagramSummary, OpenedDiagram,
    ReceiptKey, ReceiptRecord, ReceiveBatch, ReceiveOutcome, SnapshotRecord, SnapshotState,
    SnapshotTaken, SourceConnectionMapping, cloned_document, cloned_record,
    cloned_source_connections, encode_new_diagram, events_since_snapshot,
    validate_batch_shape_with_keys, validate_batch_target, validate_source_connections,
};
use crate::replay::{
    self, OpenRows, ReplayValidator, Structural, rename_document, verify_head_document_and_encode,
};
use crate::traits::DiagramRepository;
use rusqlite::types::ToSqlOutput;
use rusqlite::{Connection, OptionalExtension, ToSql, TransactionBehavior, params};
use sqlly_diagram_model::document::Diagram;
use sqlly_diagram_model::ids::{ActorId, CommandId, DiagramId, SourceId};
use sqlly_diagram_model::view::PersonalView;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

/// Schema version this build migrates to. Version 1 is the spec's four
/// tables; version 2 adds the per-user source connection sidecar.
const SCHEMA_VERSION: i32 = 2;

/// `MIGRATIONS[i]` upgrades a store at `user_version == i` to `i + 1`.
/// Open runs the steps from the store's version onward, in order, so a
/// store any number of versions behind lands here through each intervening
/// step.
const MIGRATIONS: &[&str] = &[SCHEMA_V1, SCHEMA_V2];

/// Version 1 — the Spec §12 schema, verbatim. `IF NOT EXISTS` keeps the
/// step idempotent on files created before `user_version` was stamped.
const SCHEMA_V1: &str = "CREATE TABLE IF NOT EXISTS diagram (
    id BLOB PRIMARY KEY,
    name TEXT NOT NULL,
    dialect TEXT NOT NULL,
    head_revision INTEGER NOT NULL,
    snapshot_revision INTEGER NOT NULL,
    snapshot BLOB NOT NULL,
    snapshot_hash BLOB NOT NULL,
    format_version INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS diagram_event (
    diagram_id BLOB NOT NULL,
    revision INTEGER NOT NULL,
    actor_id BLOB NOT NULL,
    command_id BLOB NOT NULL,
    event BLOB NOT NULL,
    PRIMARY KEY(diagram_id, revision),
    UNIQUE(diagram_id, actor_id, command_id),
    FOREIGN KEY(diagram_id) REFERENCES diagram(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS diagram_command_receipt (
    diagram_id BLOB NOT NULL,
    actor_id BLOB NOT NULL,
    command_id BLOB NOT NULL,
    request_hash BLOB NOT NULL,
    result BLOB NOT NULL,
    PRIMARY KEY(diagram_id, actor_id, command_id),
    FOREIGN KEY(diagram_id) REFERENCES diagram(id) ON DELETE CASCADE
);
CREATE TABLE IF NOT EXISTS diagram_local_view (
    diagram_id BLOB PRIMARY KEY,
    view_state BLOB NOT NULL,
    FOREIGN KEY(diagram_id) REFERENCES diagram(id) ON DELETE CASCADE
);";

/// Version 2 — the per-user source connection mapping (Spec §12: "store
/// local view and per-user source connection mapping separately"). It holds
/// a reference into the host's credential sidecar, never a secret, and dies
/// with its diagram.
const SCHEMA_V2: &str = "CREATE TABLE IF NOT EXISTS diagram_source_connection (
    diagram_id BLOB NOT NULL,
    source_id BLOB NOT NULL,
    connection_ref TEXT NOT NULL,
    PRIMARY KEY(diagram_id, source_id),
    FOREIGN KEY(diagram_id) REFERENCES diagram(id) ON DELETE CASCADE
);";

/// How many times `open` re-reads a diagram that kept changing under a
/// repair it was about to write.
const OPEN_REPAIR_ATTEMPTS: usize = 8;

/// How long a writer waits on a competing lock before failing.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// SQLite-backed [`DiagramRepository`]. Construct with
/// [`SqliteRepository::open`].
pub struct SqliteRepository {
    conn: Mutex<Connection>,
    path: PathBuf,
    clock: Arc<dyn Clock>,
    snapshots: SnapshotPolicy,
    backups_policy: BackupPolicy,
    validator: Arc<dyn ReplayValidator>,
}

/// A 16-byte UUID bound as a BLOB column.
#[derive(Copy, Clone)]
struct UuidBlob(uuid::Uuid);

impl ToSql for UuidBlob {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(self.0.as_bytes().as_slice()))
    }
}

/// A 32-byte hash bound as a BLOB column.
struct HashBlob([u8; 32]);

impl ToSql for HashBlob {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(ToSqlOutput::from(&self.0[..]))
    }
}

/// What a commit decided (internal; the public methods map it onto
/// `AppendOutcome` / `ReceiveOutcome`).
enum CommitOutcome {
    /// Fresh batch, written.
    Applied(AppendOutcome),
    /// Receive-mode redelivery: every command already had a receipt.
    /// Nothing was rewritten.
    Duplicate(Vec<ReceiptRecord>),
}

impl SqliteRepository {
    /// Open (creating or migrating as needed) the store at `path`.
    ///
    /// Runs the Spec §12 migration on open, enables WAL + foreign keys,
    /// and refuses a damaged store: the file must pass `PRAGMA
    /// quick_check` before any row is read.
    pub fn open(path: impl Into<PathBuf>, clock: Arc<dyn Clock>) -> Result<Self> {
        Self::open_with_config(
            path,
            clock,
            SnapshotPolicy::default(),
            BackupPolicy::default(),
            Arc::new(Structural),
        )
    }

    /// Open with explicit policy and replay validator.
    ///
    /// The integrity gate comes before anything that could write to the
    /// file: `PRAGMA quick_check` runs first, and only a store that passes
    /// it is switched to WAL or migrated. A corrupt file is therefore
    /// refused exactly as it was found.
    pub fn open_with_config(
        path: impl Into<PathBuf>,
        clock: Arc<dyn Clock>,
        snapshots: SnapshotPolicy,
        backups_policy: BackupPolicy,
        validator: Arc<dyn ReplayValidator>,
    ) -> Result<Self> {
        let path = path.into();
        let conn = Connection::open(&path).map_err(map_open_err(&path, backups_policy.keep))?;
        conn.busy_timeout(BUSY_TIMEOUT).map_err(map_sql_err)?;

        let repo = Self {
            conn: Mutex::new(conn),
            path,
            clock,
            snapshots,
            backups_policy,
            validator,
        };
        repo.check_integrity()?;

        // WAL persists in the file where the filesystem supports it
        // ("journal_mode" answers with the engaged mode); the per-connection
        // pragmas always apply.
        {
            let conn = repo.lock();
            let _journal: String = conn
                .query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))
                .map_err(map_open_err(&repo.path, repo.backups_policy.keep))?;
            conn.execute_batch(
                "PRAGMA foreign_keys=ON;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA temp_store=MEMORY;
                 PRAGMA cache_size=-16000;
                 PRAGMA mmap_size=67108864;",
            )
            .map_err(map_sql_err)?;
        }
        repo.migrate()?;
        Ok(repo)
    }

    /// The database file this store fronts.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().expect("sqlite store mutex poisoned")
    }

    /// Migration on open: run every step from the store's `user_version` to
    /// this build's [`SCHEMA_VERSION`], in one transaction, and refuse
    /// stores written by a newer build.
    fn migrate(&self) -> Result<()> {
        let mut conn = self.lock();
        let stamped: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(map_sql_err)?;
        let version = i32::try_from(stamped).map_err(|_| {
            store_corrupt(format!(
                "database schema version {stamped} is not a schema version this build can read"
            ))
        })?;
        if version > SCHEMA_VERSION {
            return Err(StorageError::Invalid(format!(
                "database schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
            )));
        }
        if version < 0 {
            return Err(store_corrupt(format!(
                "database schema version {stamped} is negative"
            )));
        }
        if version == SCHEMA_VERSION {
            return Ok(());
        }
        let migration = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        for step in MIGRATIONS.iter().skip(version as usize) {
            migration.execute_batch(step).map_err(map_sql_err)?;
        }
        migration
            .execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))
            .map_err(map_sql_err)?;
        migration.commit().map_err(map_sql_err)?;
        Ok(())
    }

    /// A damaged store never reaches the repository surface: quick_check
    /// gates every open, and the failure names the newest backup.
    fn check_integrity(&self) -> Result<()> {
        let conn = self.lock();
        let verdicts: Vec<String> = conn
            .prepare("PRAGMA quick_check")
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| row.get::<_, String>(0))
                    .and_then(|rows| rows.collect())
            })
            .map_err(map_open_err(&self.path, self.backups_policy.keep))?;
        // A healthy store answers with the single row `ok`; a damaged one
        // answers with one row per problem, so every row has to be read.
        if verdicts.len() == 1 && verdicts[0].eq_ignore_ascii_case("ok") {
            return Ok(());
        }
        let reason = if verdicts.is_empty() {
            "returned no verdict".to_owned()
        } else {
            verdicts.join("; ")
        };
        Err(StorageError::Corrupt {
            diagram: DiagramId::from(uuid::Uuid::nil()),
            reason: format!("store failed PRAGMA quick_check: {reason}"),
            backup: newest_backup(&self.path, self.backups_policy.keep),
        })
    }

    /// Cut a fresh `VACUUM INTO` backup into slot 1 of the rolling ring.
    /// VACUUM cannot run inside a transaction, so callers cut backups
    /// before opening their write transaction.
    ///
    /// The new backup is produced *before* the ring is touched: it lands on
    /// a temporary sibling first, and the existing slots only move once
    /// that file is complete. A full disk or an I/O error therefore leaves
    /// every existing backup exactly where it was, and removes the
    /// temporary file.
    fn cut_backup_with_conn(&self, conn: &Connection) -> Result<BackupInfo> {
        let keep = self.backups_policy.keep.max(1);
        let temp = temp_backup_path(&self.path);
        let target = backup_path(&self.path, 1);
        // A leftover from an interrupted run would make VACUUM INTO refuse
        // the name; it is by definition not a backup.
        if temp.exists() {
            std::fs::remove_file(&temp).map_err(|e| {
                StorageError::Io(format!(
                    "could not remove the stale temporary backup {}: {e}",
                    temp.display()
                ))
            })?;
        }
        // 1. Produce the new backup. Nothing existing has been touched yet,
        //    so a failure here (disk full, I/O error) costs nothing.
        if let Err(e) = conn.execute(
            "VACUUM INTO ?1",
            params![temp.to_string_lossy().to_string()],
        ) {
            let _ = std::fs::remove_file(&temp);
            return Err(map_sql_err(e));
        }

        // 2. Move it into slot 1, shifting the existing ring up one slot.
        //    A slot left in the overflow position by an interrupted earlier
        //    cut is gone now either way: its successors are about to move
        //    past it, and the complete replacement is already on disk.
        let _ = std::fs::remove_file(backup_path(&self.path, keep + 1));
        let moved = match shift_ring_up(&self.path, keep) {
            Ok(moved) => moved,
            Err(error) => {
                // `shift_ring_up` already put the slots it moved back.
                let _ = std::fs::remove_file(&temp);
                return Err(error);
            }
        };
        if let Err(e) = std::fs::rename(&temp, &target) {
            rotate_ring_down(&self.path, &moved);
            let _ = std::fs::remove_file(&temp);
            return Err(StorageError::Io(format!(
                "could not move the new backup into {}: {e}",
                target.display()
            )));
        }

        // 3. The ring is complete with the new backup in place: drop the
        //    slot that overflowed. Nothing else ever deletes a backup.
        let _ = std::fs::remove_file(backup_path(&self.path, keep + 1));
        Ok(BackupInfo {
            seq: 1,
            taken_at_millis: self.clock.now_millis(),
            path: Some(target),
        })
    }

    /// Read the diagram row plus the post-snapshot event rows for `open`.
    ///
    /// Both reads share one read transaction. Without that, a compaction
    /// committing on another connection between the two queries would pair
    /// the old snapshot with the new, already-pruned log — a healthy store
    /// would look like it had lost its tail, and the repair would then cut
    /// it off for real. A read transaction sees one committed state.
    fn gather_open_rows(&self, id: DiagramId) -> Result<OpenRows> {
        let mut conn = self.lock();
        let read = conn.transaction().map_err(map_sql_err)?;
        let row = {
            let mut stmt = read
                .prepare_cached(
                    "SELECT name, dialect, head_revision, snapshot_revision, snapshot,
                            snapshot_hash, format_version, updated_at
                     FROM diagram WHERE id = ?1",
                )
                .map_err(map_sql_err)?;
            stmt.query_row(params![UuidBlob(id.as_uuid())], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, Vec<u8>>(4)?,
                    row.get::<_, Vec<u8>>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?
        };
        let Some((
            name,
            dialect_token,
            head_revision,
            snapshot_revision,
            snapshot_blob,
            snapshot_hash_blob,
            format_version,
            updated_at,
        )) = row
        else {
            return Err(StorageError::UnknownDiagram { diagram: id });
        };
        let record = decode_record(
            id,
            name,
            dialect_token,
            head_revision,
            snapshot_revision,
            format_version,
            updated_at,
        )?;

        let event_rows: Vec<replay::EventRow> = {
            let mut statement = read
                .prepare_cached(
                    "SELECT revision, actor_id, command_id, event
                     FROM diagram_event
                     WHERE diagram_id = ?1 AND revision > ?2
                     ORDER BY revision ASC",
                )
                .map_err(map_sql_err)?;
            let mapped = statement
                .query_map(params![UuidBlob(id.as_uuid()), snapshot_revision], |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, Vec<u8>>(2)?,
                        row.get::<_, Vec<u8>>(3)?,
                    ))
                })
                .map_err(map_sql_err)?;
            let mut rows = Vec::new();
            for row in mapped {
                let (revision, actor, command, blob) = row.map_err(map_sql_err)?;
                rows.push(replay::EventRow {
                    revision: u64_i64_back(revision, "revision", id)?,
                    actor_id: ActorId::from(bytes_to_uuid(&actor, "actor_id", id)?),
                    command_id: CommandId::from(bytes_to_uuid(&command, "command_id", id)?),
                    event_blob: blob,
                });
            }
            rows
        };
        // Read-only: dropping the transaction rolls it back, releasing the
        // read snapshot without a write.
        drop(read);

        Ok(OpenRows {
            record,
            snapshot_hash: bytes_to_hash(&snapshot_hash_blob, id, "snapshot_hash")?,
            snapshot_blob,
            event_rows,
        })
    }

    /// Attach the newest backup path to a `Corrupt` error (the store never
    /// rewrites damaged data on this path — it points at the backup).
    fn with_backup_hint(&self, err: StorageError) -> StorageError {
        match err {
            StorageError::Corrupt {
                diagram,
                reason,
                backup: None,
            } => StorageError::Corrupt {
                diagram,
                reason,
                backup: newest_backup(&self.path, self.backups_policy.keep),
            },
            other => other,
        }
    }

    /// Shared commit path for `append` (strict) and `receive` (dedupe
    /// first): one `BEGIN IMMEDIATE` transaction does the dedupe scan, the
    /// head compare, the event + receipt writes, the head update and (when
    /// the policy trips) the snapshot + prune.
    fn commit(
        &self,
        diagram_id: DiagramId,
        expected_head: u64,
        entries: Vec<AcceptedEvent>,
        post_state: &Diagram,
        dedupe: bool,
    ) -> Result<CommitOutcome> {
        validate_batch_target(diagram_id, &entries, post_state)?;

        // Pre-validate, parse UUIDs, and encode event + result blobs up front
        // without cloning `AcceptedEvent` or holding the SQLite mutex.
        let mut prepared = Vec::with_capacity(entries.len());
        let mut entry_bytes: u64 = 0;
        for entry in entries {
            encoding::validate_committed_batch(&entry.event)?;
            let actor_id = entry.actor()?;
            let command_id = entry.command()?;
            let event_blob = encoding::encode_event(&entry.event);
            let result_blob = encoding::encode_result(&entry.result)?;
            entry_bytes += event_blob.len() as u64;
            let key = ReceiptKey {
                diagram_id,
                actor_id,
                command_id,
            };
            prepared.push((entry, key, event_blob, result_blob));
        }

        let mut conn = self.lock();

        // Pre-check snapshot backlog before opening the write transaction
        // (VACUUM INTO cannot run inside a transaction). Also cache the
        // observed `(head, snapshot_revision, bytes_since)` so if the row does
        // not move before `BEGIN IMMEDIATE`, we skip the duplicate SUM scan.
        let pre_state = read_snapshot_state(&conn, diagram_id)?;
        let entries_len = prepared.len() as u64;
        if pre_state.head_revision <= expected_head
            && self.snapshots.should_snapshot(
                pre_state.events_since_snapshot + entries_len,
                pre_state.event_bytes_since_snapshot + entry_bytes,
            )
        {
            // In receive mode, skip VACUUM INTO if every entry is already
            // recorded as a duplicate receipt (nothing will be written).
            let skip_for_dedupe = if dedupe {
                let mut all_present = true;
                for (_, key, _, _) in &prepared {
                    if !receipt_exists(&conn, *key)? {
                        all_present = false;
                        break;
                    }
                }
                all_present
            } else {
                false
            };
            if !skip_for_dedupe {
                self.cut_backup_with_conn(&conn)?;
            }
        }

        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;

        // The diagram row anchors every check below.
        let (current_head, snapshot_revision) = read_revisions(&transaction, diagram_id)?;

        // Dedupe (receive path) before shape checks: redeliveries carry
        // original revisions that legitimately sit below the head.
        if dedupe {
            let mut recorded = Vec::new();
            for (entry, key, _, _) in &prepared {
                if let Some(stored) = read_receipt(&transaction, *key)? {
                    if stored.request_hash != entry.request_hash {
                        return Err(StorageError::ReceiptHashMismatch {
                            actor_id: key.actor_id,
                            command_id: key.command_id,
                        });
                    }
                    recorded.push(stored);
                }
            }
            if recorded.len() == prepared.len() {
                transaction.commit().map_err(map_sql_err)?;
                return Ok(CommitOutcome::Duplicate(recorded));
            }
            if !recorded.is_empty() {
                return Err(StorageError::PartialReceive {
                    diagram: diagram_id,
                    reason: "some commands in the batch were already received".to_owned(),
                });
            }
        }

        // Shape + head-revision compare (optimistic concurrency).
        {
            let shape_refs: Vec<(ActorId, CommandId, &AcceptedEvent)> = prepared
                .iter()
                .map(|(e, k, _, _)| (k.actor_id, k.command_id, e))
                .collect();
            validate_batch_shape_with_keys(expected_head, &shape_refs)?;
        }
        if current_head != expected_head {
            return Err(StorageError::HeadConflict {
                expected: expected_head,
                actual: current_head,
            });
        }

        // Duplicate commands. When `dedupe == true`, we already confirmed no
        // receipt exists for any entry above, so only check `diagram_event`.
        for (_, key, _, _) in &prepared {
            if (!dedupe && receipt_exists(&transaction, *key)?) || event_exists(&transaction, *key)?
            {
                return Err(StorageError::DuplicateCommand {
                    diagram: diagram_id,
                    actor: key.actor_id,
                    command: key.command_id,
                });
            }
        }

        // Write phase: hoist cached statements outside the loop.
        let now = millis_i64(self.clock.now_millis())?;
        {
            let mut insert_event = transaction
                .prepare_cached(
                    "INSERT INTO diagram_event
                        (diagram_id, revision, actor_id, command_id, event)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(map_sql_err)?;
            let mut insert_receipt = transaction
                .prepare_cached(
                    "INSERT INTO diagram_command_receipt
                        (diagram_id, actor_id, command_id, request_hash, result)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )
                .map_err(map_sql_err)?;
            let diag_blob = UuidBlob(diagram_id.as_uuid());
            for (entry, key, event_blob, result_blob) in &prepared {
                insert_event
                    .execute(params![
                        diag_blob,
                        revision_i64(entry.event.revision)?,
                        UuidBlob(key.actor_id.as_uuid()),
                        UuidBlob(key.command_id.as_uuid()),
                        event_blob.as_slice()
                    ])
                    .map_err(|e| {
                        map_constraint(e, || StorageError::DuplicateCommand {
                            diagram: diagram_id,
                            actor: key.actor_id,
                            command: key.command_id,
                        })
                    })?;
                insert_receipt
                    .execute(params![
                        diag_blob,
                        UuidBlob(key.actor_id.as_uuid()),
                        UuidBlob(key.command_id.as_uuid()),
                        HashBlob(entry.request_hash),
                        result_blob.as_slice()
                    ])
                    .map_err(|e| {
                        map_constraint(e, || StorageError::DuplicateCommand {
                            diagram: diagram_id,
                            actor: key.actor_id,
                            command: key.command_id,
                        })
                    })?;
            }
        }

        let head = expected_head + entries_len;
        {
            let mut update_head = transaction
                .prepare_cached(
                    "UPDATE diagram SET head_revision = ?2, updated_at = ?3, name = ?4
                     WHERE id = ?1",
                )
                .map_err(map_sql_err)?;
            update_head
                .execute(params![
                    UuidBlob(diagram_id.as_uuid()),
                    revision_i64(head)?,
                    now,
                    post_state.name.as_str()
                ])
                .map_err(map_sql_err)?;
        }

        // Reuse the pre-transaction byte sum when the row didn't move before
        // `BEGIN IMMEDIATE`, avoiding a second `SUM(LENGTH(event))` table scan.
        let known_bytes_after = if pre_state.head_revision == current_head
            && pre_state.snapshot_revision == snapshot_revision
        {
            Some(pre_state.event_bytes_since_snapshot + entry_bytes)
        } else {
            None
        };

        // Snapshot threshold, same transaction as the writes.
        let snapshot = Self::snapshot_in_transaction(
            &transaction,
            diagram_id,
            self.snapshots,
            post_state,
            head,
            snapshot_revision,
            known_bytes_after,
            now,
        )?;

        transaction.commit().map_err(map_sql_err)?;
        Ok(CommitOutcome::Applied(AppendOutcome {
            head_revision: head,
            events_written: entries_len,
            snapshot,
        }))
    }

    /// Write an open-repair that was decided from a row last seen at
    /// `observed` (`head_revision`, `snapshot_revision`).
    fn apply_open_repair(
        &self,
        id: DiagramId,
        observed: (u64, u64),
        repair: crate::records::Repair,
    ) -> Result<bool> {
        // Backup first: the damaged store is never silently overwritten —
        // the backup preserves the state as found.
        let mut conn = self.lock();
        self.cut_backup_with_conn(&conn)?;
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        if read_revisions(&transaction, id)? != observed {
            // Dropping the transaction rolls it back.
            return Ok(false);
        }
        let now = millis_i64(self.clock.now_millis())?;
        {
            let mut update_head = transaction
                .prepare_cached(
                    "UPDATE diagram SET head_revision = ?2, updated_at = ?3 WHERE id = ?1",
                )
                .map_err(map_sql_err)?;
            update_head
                .execute(params![
                    UuidBlob(id.as_uuid()),
                    revision_i64(repair.rolled_back_to)?,
                    now
                ])
                .map_err(map_sql_err)?;
        }
        {
            let mut delete_events = transaction
                .prepare_cached("DELETE FROM diagram_event WHERE diagram_id = ?1 AND revision > ?2")
                .map_err(map_sql_err)?;
            delete_events
                .execute(params![
                    UuidBlob(id.as_uuid()),
                    revision_i64(repair.rolled_back_to)?
                ])
                .map_err(map_sql_err)?;
        }
        transaction.commit().map_err(map_sql_err)?;
        Ok(true)
    }

    /// Write a pre-encoded and pre-hashed `document` — already established to
    /// be the state at `snapshotted_head` — as the snapshot at that revision,
    /// pruning the events it absorbs.
    fn write_head_snapshot_encoded(
        &self,
        id: DiagramId,
        document: &Diagram,
        blob: &[u8],
        hash: [u8; 32],
        snapshotted_head: u64,
        interleave: impl FnOnce(),
    ) -> Result<SnapshotRecord> {
        interleave();
        let mut conn = self.lock();
        // Backup before a forced compaction, same as an automatic one.
        self.cut_backup_with_conn(&conn)?;

        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let (head, snapshot_revision) = read_revisions(&transaction, id)?;
        if head != snapshotted_head {
            return Err(StorageError::HeadConflict {
                expected: snapshotted_head,
                actual: head,
            });
        }
        let now = millis_i64(self.clock.now_millis())?;
        write_snapshot(
            &transaction,
            id,
            document.name.as_str(),
            blob,
            hash,
            head,
            snapshot_revision,
            now,
        )?;
        transaction.commit().map_err(map_sql_err)?;

        Ok(SnapshotRecord {
            revision: head,
            blob_len: blob.len(),
            blob_hash: hash,
            document: document.clone(),
        })
    }

    /// [`DiagramRepository::snapshot_now`] with `interleave` run in the
    /// window between the head being read and the write transaction taking
    /// the lock — exactly where a concurrent writer would land. Tests only:
    /// production has no way to pause there, which is the point of the
    /// re-check that follows.
    #[cfg(test)]
    pub(crate) fn snapshot_now_interleaved(
        &self,
        id: DiagramId,
        document: &Diagram,
        interleave: impl FnOnce(),
    ) -> Result<SnapshotRecord> {
        let (head, blob, hash) = verify_head_document_and_encode(self, id, document)?;
        self.write_head_snapshot_encoded(id, document, &blob, hash, head, interleave)
    }

    /// The compaction half of a write transaction: check the policy against
    /// the post-append backlog, and on a trip write the snapshot and prune
    /// the eligible rows — atomically.
    #[allow(clippy::too_many_arguments)]
    fn snapshot_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        diagram_id: DiagramId,
        policy: SnapshotPolicy,
        post_state: &Diagram,
        head: u64,
        snapshot_revision: u64,
        known_bytes_after: Option<u64>,
        now: i64,
    ) -> Result<Option<SnapshotTaken>> {
        let events_since = events_since_snapshot(head, snapshot_revision, diagram_id)?;
        let should_trip = if policy.should_snapshot(events_since, 0) {
            true
        } else {
            let bytes_since = match known_bytes_after {
                Some(bytes) => bytes,
                None => {
                    let mut stmt = transaction
                        .prepare_cached(
                            "SELECT COALESCE(SUM(LENGTH(event)), 0) FROM diagram_event
                             WHERE diagram_id = ?1 AND revision > ?2",
                        )
                        .map_err(map_sql_err)?;
                    let sum: i64 = stmt
                        .query_row(
                            params![
                                UuidBlob(diagram_id.as_uuid()),
                                revision_i64(snapshot_revision)?
                            ],
                            |row| row.get(0),
                        )
                        .map_err(map_sql_err)?;
                    sum.max(0) as u64
                }
            };
            policy.should_snapshot(events_since, bytes_since)
        };
        if !should_trip {
            return Ok(None);
        }
        let blob = encoding::encode_document(post_state)?;
        let hash = encoding::snapshot_hash(&blob);
        write_snapshot(
            transaction,
            diagram_id,
            post_state.name.as_str(),
            &blob,
            hash,
            head,
            snapshot_revision,
            now,
        )
        .map(Some)
    }
}

/// Write an encoded document as the snapshot at `at_revision` and prune the
/// event rows it absorbs, in the caller's transaction. The library name
/// follows the document's, as it does on every write.
#[allow(clippy::too_many_arguments)]
fn write_snapshot(
    transaction: &rusqlite::Transaction<'_>,
    diagram_id: DiagramId,
    name: &str,
    blob: &[u8],
    blob_hash: [u8; 32],
    at_revision: u64,
    current_snapshot_revision: u64,
    now: i64,
) -> Result<SnapshotTaken> {
    if at_revision < current_snapshot_revision {
        return Err(StorageError::Invalid(format!(
            "a snapshot cannot move backwards: the store is compacted to {current_snapshot_revision}, the request names {at_revision}"
        )));
    }
    {
        let mut update = transaction
            .prepare_cached(
                "UPDATE diagram
                 SET snapshot = ?2, snapshot_hash = ?3, snapshot_revision = ?4, updated_at = ?5,
                     name = ?6
                 WHERE id = ?1",
            )
            .map_err(map_sql_err)?;
        update
            .execute(params![
                UuidBlob(diagram_id.as_uuid()),
                blob,
                HashBlob(blob_hash),
                revision_i64(at_revision)?,
                now,
                name
            ])
            .map_err(map_sql_err)?;
    }
    let pruned = {
        let mut delete = transaction
            .prepare_cached("DELETE FROM diagram_event WHERE diagram_id = ?1 AND revision <= ?2")
            .map_err(map_sql_err)?;
        delete
            .execute(params![
                UuidBlob(diagram_id.as_uuid()),
                revision_i64(at_revision)?
            ])
            .map_err(map_sql_err)? as u64
    };
    Ok(SnapshotTaken {
        revision: at_revision,
        pruned_events: pruned,
        blob_len: blob.len(),
    })
}

impl DiagramRepository for SqliteRepository {
    fn create(&self, record: DiagramRecord, initial_document: &Diagram) -> Result<DiagramRecord> {
        let blob = encode_new_diagram(&record, initial_document)?;
        let conn = self.lock();
        insert_diagram(&conn, self.clock.as_ref(), record, &blob)
    }

    fn open(&self, id: DiagramId) -> Result<OpenedDiagram> {
        // Read, plan, then write the repair only if the row is still the one
        // the plan was made from. Another connection can append to, compact
        // or delete the diagram between the read and the repair's
        // transaction, and a repair written from stale rows could drop an
        // event that was acknowledged in the meantime. The repair
        // transaction re-checks; a changed row is re-read and re-planned.
        for _ in 0..OPEN_REPAIR_ATTEMPTS {
            let rows = self
                .gather_open_rows(id)
                .map_err(|e| self.with_backup_hint(e))?;
            let observed = (rows.record.head_revision, rows.record.snapshot_revision);
            let plan = replay::open_core(id, rows, self.validator.as_ref())
                .map_err(|e| self.with_backup_hint(e))?;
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
            if self.apply_open_repair(id, observed, repair)? {
                opened.record.head_revision = repair.rolled_back_to;
                return Ok(opened);
            }
        }
        Err(StorageError::Io(format!(
            "diagram {id} kept changing while its event log was being repaired; open it again"
        )))
    }

    fn append(&self, batch: crate::records::AppendBatch) -> Result<AppendOutcome> {
        match self.commit(
            batch.diagram_id,
            batch.expected_head,
            batch.entries,
            &batch.post_state,
            false,
        )? {
            CommitOutcome::Applied(outcome) => Ok(outcome),
            // Dedupe only runs in receive mode; strict append reports
            // duplicates through the receipt/event UNIQUE checks.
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
        let conn = self.lock();
        let row = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT snapshot_revision, snapshot, snapshot_hash FROM diagram WHERE id = ?1",
                )
                .map_err(map_sql_err)?;
            stmt.query_row(params![UuidBlob(id.as_uuid())], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?
        };
        let Some((snapshot_revision, blob, hash_blob)) = row else {
            return Err(StorageError::UnknownDiagram { diagram: id });
        };
        drop(conn);

        // Hash check on every read, not only on open.
        let hash = bytes_to_hash(&hash_blob, id, "snapshot_hash")?;
        if encoding::snapshot_hash(&blob) != hash {
            return Err(StorageError::Corrupt {
                diagram: id,
                reason: "snapshot hash does not match the stored bytes".to_owned(),
                backup: newest_backup(&self.path, self.backups_policy.keep),
            });
        }
        let document =
            encoding::decode_document(id, &blob).map_err(|e| self.with_backup_hint(e))?;
        Ok(SnapshotRecord {
            revision: u64_i64_back(snapshot_revision, "snapshot_revision", id)?,
            blob_len: blob.len(),
            blob_hash: hash,
            document,
        })
    }

    fn snapshot_state(&self, id: DiagramId) -> Result<SnapshotState> {
        let conn = self.lock();
        read_snapshot_state(&conn, id)
    }

    fn snapshot_now(&self, id: DiagramId, document: &Diagram) -> Result<SnapshotRecord> {
        let (head, blob, hash) = verify_head_document_and_encode(self, id, document)?;
        self.write_head_snapshot_encoded(id, document, &blob, hash, head, || {})
    }

    fn rename(&self, id: DiagramId, new_name: &str) -> Result<DiagramRecord> {
        rename_document(self, id, new_name, |document, head| {
            let blob = encoding::encode_document(document)?;
            let hash = encoding::snapshot_hash(&blob);
            self.write_head_snapshot_encoded(id, document, &blob, hash, head, || {})?;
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

        // One transaction: a clone without its connection mapping would be
        // a copy that cannot reach the database it was imported from.
        let mut conn = self.lock();
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let record = insert_diagram(&transaction, self.clock.as_ref(), record, &blob)?;
        let mapping = read_source_connections(&transaction, source_id)?;
        if let Some(mapping) = mapping {
            let mapping = cloned_source_connections(&mapping, new_id, fresh_ids);
            write_source_connections(&transaction, new_id, &mapping)?;
        }
        transaction.commit().map_err(map_sql_err)?;
        Ok(record)
    }

    fn load_source_connections(&self, id: DiagramId) -> Result<Option<SourceConnectionMapping>> {
        let conn = self.lock();
        let mapping = read_source_connections(&conn, id)?;
        // A diagram that is not stored has no mapping to load; the read
        // alone cannot tell "nothing stored" from "no such diagram".
        if mapping.is_none() {
            require_diagram(&conn, id)?;
        }
        Ok(mapping)
    }

    fn save_source_connections(
        &self,
        id: DiagramId,
        mapping: &SourceConnectionMapping,
    ) -> Result<()> {
        let mut conn = self.lock();
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        write_source_connections(&transaction, id, mapping)?;
        transaction.commit().map_err(map_sql_err)?;
        Ok(())
    }

    fn receipt(&self, key: ReceiptKey) -> Result<Option<ReceiptRecord>> {
        let conn = self.lock();
        read_receipt(&conn, key)
    }

    fn load_view_state(&self, id: DiagramId) -> Result<Option<PersonalView>> {
        let conn = self.lock();
        let blob: Option<Vec<u8>> = {
            let mut stmt = conn
                .prepare_cached("SELECT view_state FROM diagram_local_view WHERE diagram_id = ?1")
                .map_err(map_sql_err)?;
            stmt.query_row(params![UuidBlob(id.as_uuid())], |row| row.get(0))
                .optional()
                .map_err(map_sql_err)?
        };
        drop(conn);
        blob.map(|bytes| {
            serde_json::from_slice(&bytes).map_err(|e| StorageError::ViewState(e.to_string()))
        })
        .transpose()
    }

    fn save_view_state(&self, id: DiagramId, view: &PersonalView) -> Result<()> {
        let blob = serde_json::to_vec(view).map_err(|e| StorageError::ViewState(e.to_string()))?;
        let mut conn = self.lock();
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        // The FK enforces the diagram's existence; translate the violation.
        {
            let mut stmt = transaction
                .prepare_cached(
                    "INSERT INTO diagram_local_view (diagram_id, view_state) VALUES (?1, ?2)
                     ON CONFLICT(diagram_id) DO UPDATE SET view_state = excluded.view_state",
                )
                .map_err(map_sql_err)?;
            stmt.execute(params![UuidBlob(id.as_uuid()), blob])
                .map_err(|e| map_constraint(e, || StorageError::UnknownDiagram { diagram: id }))?;
        }
        transaction.commit().map_err(map_sql_err)?;
        Ok(())
    }

    fn delete_view_state(&self, id: DiagramId) -> Result<()> {
        let conn = self.lock();
        let mut stmt = conn
            .prepare_cached("DELETE FROM diagram_local_view WHERE diagram_id = ?1")
            .map_err(map_sql_err)?;
        stmt.execute(params![UuidBlob(id.as_uuid())])
            .map_err(map_sql_err)?;
        Ok(())
    }

    fn list(&self) -> Result<Vec<DiagramSummary>> {
        let conn = self.lock();
        let mapped = conn
            .prepare_cached(
                "SELECT id, name, dialect, head_revision, snapshot_revision, format_version,
                        updated_at
                 FROM diagram
                 ORDER BY updated_at DESC, id ASC",
            )
            .and_then(|mut statement| {
                statement
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, Vec<u8>>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                        ))
                    })
                    .map(|rows| rows.collect::<std::result::Result<Vec<_>, _>>())
            })
            .map_err(map_sql_err)?;
        let rows = mapped.map_err(map_sql_err)?;
        let mut summaries = Vec::with_capacity(rows.len());
        for (id_blob, name, dialect_token, head, snapshot, format_version, updated_at) in rows {
            let id = DiagramId::from(bytes_to_uuid(
                &id_blob,
                "id",
                DiagramId::from(uuid::Uuid::nil()),
            )?);
            summaries.push(decode_record(
                id,
                name,
                dialect_token,
                head,
                snapshot,
                format_version,
                updated_at,
            )?);
        }
        Ok(summaries)
    }

    fn delete(&self, id: DiagramId) -> Result<()> {
        let mut conn = self.lock();
        let transaction = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(map_sql_err)?;
        let deleted = {
            let mut stmt = transaction
                .prepare_cached("DELETE FROM diagram WHERE id = ?1")
                .map_err(map_sql_err)?;
            stmt.execute(params![UuidBlob(id.as_uuid())])
                .map_err(map_sql_err)?
        };
        transaction.commit().map_err(map_sql_err)?;
        if deleted == 0 {
            return Err(StorageError::UnknownDiagram { diagram: id });
        }
        Ok(())
    }

    fn backups(&self) -> Result<Vec<BackupInfo>> {
        let mut infos = Vec::new();
        for seq in 1..=self.backups_policy.keep.max(1) {
            let path = backup_path(&self.path, seq);
            if !path.exists() {
                continue;
            }
            let taken_at = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
                .map(|age| age.as_millis() as u64)
                .unwrap_or(0);
            infos.push(BackupInfo {
                seq,
                taken_at_millis: taken_at,
                path: Some(path),
            });
        }
        Ok(infos)
    }

    fn record(&self, id: DiagramId) -> Result<DiagramRecord> {
        let conn = self.lock();
        let row = {
            let mut stmt = conn
                .prepare_cached(
                    "SELECT name, dialect, head_revision, snapshot_revision, format_version,
                            updated_at
                     FROM diagram WHERE id = ?1",
                )
                .map_err(map_sql_err)?;
            stmt.query_row(params![UuidBlob(id.as_uuid())], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, i64>(4)?,
                    row.get::<_, i64>(5)?,
                ))
            })
            .optional()
            .map_err(map_sql_err)?
        };
        let Some((name, dialect_token, head, snapshot, format_version, updated_at)) = row else {
            return Err(StorageError::UnknownDiagram { diagram: id });
        };
        decode_record(
            id,
            name,
            dialect_token,
            head,
            snapshot,
            format_version,
            updated_at,
        )
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn backup_path(db: &Path, seq: u32) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_owned();
    name.push(format!(".backup-{seq}"));
    db.with_file_name(name)
}

/// Where a new backup is built before it joins the ring (see
/// [`SqliteRepository::cut_backup`]).
fn temp_backup_path(db: &Path) -> PathBuf {
    let mut name = db.file_name().unwrap_or_default().to_owned();
    name.push(".backup-tmp");
    db.with_file_name(name)
}

/// Move every occupied slot of the ring up one (`1→2`, …, `keep→keep+1`),
/// highest first so that no rename lands on a slot that still holds a
/// backup. Returns the slots that moved.
///
/// On a failure the slots already moved are put back before the error is
/// returned, so the ring is either fully shifted or exactly as it was.
fn shift_ring_up(db: &Path, keep: u32) -> Result<Vec<u32>> {
    let mut moved = Vec::new();
    for slot in (1..=keep).rev() {
        let from = backup_path(db, slot);
        if !from.exists() {
            continue;
        }
        if let Err(e) = std::fs::rename(&from, backup_path(db, slot + 1)) {
            rotate_ring_down(db, &moved);
            return Err(StorageError::Io(format!(
                "could not rotate the backup ring, moving {} failed: {e}",
                from.display()
            )));
        }
        moved.push(slot);
    }
    Ok(moved)
}

/// Put slots moved by [`shift_ring_up`] back where they came from. Best
/// effort by design: it only runs while a failure is already being reported.
fn rotate_ring_down(db: &Path, moved: &[u32]) {
    for slot in moved {
        let _ = std::fs::rename(backup_path(db, slot + 1), backup_path(db, *slot));
    }
}

/// Newest existing backup file, slot 1 first.
fn newest_backup(db: &Path, keep: u32) -> Option<PathBuf> {
    (1..=keep.max(1))
        .map(|seq| backup_path(db, seq))
        .find(|path| path.exists())
}

/// A store-level failure with no diagram to attribute it to.
fn store_corrupt(reason: String) -> StorageError {
    StorageError::Corrupt {
        diagram: DiagramId::from(uuid::Uuid::nil()),
        reason,
        backup: None,
    }
}

/// Decode the scalar columns of a `diagram` row. Each value is checked as
/// it is read back: a column that cannot hold what it claims is corruption
/// to report, not a value to clamp.
fn decode_record(
    id: DiagramId,
    name: String,
    dialect_token: String,
    head_revision: i64,
    snapshot_revision: i64,
    format_version: i64,
    updated_at: i64,
) -> Result<DiagramRecord> {
    Ok(DiagramRecord {
        id,
        name,
        dialect: encoding::dialect_from_token(&dialect_token)?,
        head_revision: u64_i64_back(head_revision, "head_revision", id)?,
        snapshot_revision: u64_i64_back(snapshot_revision, "snapshot_revision", id)?,
        format_version: format_version_u32(format_version, id)?,
        updated_at_millis: u64_i64_back(updated_at, "updated_at", id)?,
    })
}

/// The `format_version` column as the `u32` the document model carries. A
/// negative value or one past `u32::MAX` is corruption; coercing it to 0
/// would silently relabel the stored documents as a version nothing wrote.
fn format_version_u32(value: i64, diagram: DiagramId) -> Result<u32> {
    u32::try_from(value).map_err(|_| StorageError::Corrupt {
        diagram,
        reason: format!(
            "format_version column holds {value}, which is not a document format version (0..={})",
            u32::MAX
        ),
        backup: None,
    })
}

/// Read `(head_revision, snapshot_revision, event_bytes_since_snapshot)` using
/// a cached prepared statement.
fn read_snapshot_state(conn: &Connection, id: DiagramId) -> Result<SnapshotState> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT head_revision, snapshot_revision,
                    COALESCE((SELECT SUM(LENGTH(event)) FROM diagram_event
                              WHERE diagram_id = diagram.id
                                AND revision > diagram.snapshot_revision), 0)
             FROM diagram WHERE id = ?1",
        )
        .map_err(map_sql_err)?;
    let row = stmt
        .query_row(params![UuidBlob(id.as_uuid())], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .optional()
        .map_err(map_sql_err)?;
    let Some((head_revision, snapshot_revision, event_bytes)) = row else {
        return Err(StorageError::UnknownDiagram { diagram: id });
    };
    let head = u64_i64_back(head_revision, "head_revision", id)?;
    let snapshot_revision = u64_i64_back(snapshot_revision, "snapshot_revision", id)?;
    SnapshotState::from_revisions(head, snapshot_revision, event_bytes.max(0) as u64, id)
}

/// The `(head_revision, snapshot_revision)` of a stored diagram row, with
/// the invariant checked where the values are read: a snapshot beyond its
/// head is a corrupt row ([`crate::records::events_since_snapshot`]).
fn read_revisions(conn: &Connection, diagram_id: DiagramId) -> Result<(u64, u64)> {
    let mut stmt = conn
        .prepare_cached("SELECT head_revision, snapshot_revision FROM diagram WHERE id = ?1")
        .map_err(map_sql_err)?;
    let (head, snapshot) = stmt
        .query_row(params![UuidBlob(diagram_id.as_uuid())], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .optional()
        .map_err(map_sql_err)?
        .ok_or(StorageError::UnknownDiagram {
            diagram: diagram_id,
        })?;
    let head = u64_i64_back(head, "head_revision", diagram_id)?;
    let snapshot = u64_i64_back(snapshot, "snapshot_revision", diagram_id)?;
    events_since_snapshot(head, snapshot, diagram_id)?;
    Ok((head, snapshot))
}

/// Insert a new diagram row with its revision-0 snapshot.
fn insert_diagram(
    conn: &Connection,
    clock: &dyn Clock,
    mut record: DiagramRecord,
    blob: &[u8],
) -> Result<DiagramRecord> {
    let now = clock.now_millis();
    let now_sql = millis_i64(now)?;
    let hash = encoding::snapshot_hash(blob);
    let dialect = encoding::dialect_token_str(record.dialect);
    let mut stmt = conn
        .prepare_cached(
            "INSERT INTO diagram
                (id, name, dialect, head_revision, snapshot_revision, snapshot, snapshot_hash,
                 format_version, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .map_err(map_sql_err)?;
    stmt.execute(params![
        UuidBlob(record.id.as_uuid()),
        record.name.as_str(),
        dialect,
        revision_i64(record.head_revision)?,
        revision_i64(record.snapshot_revision)?,
        blob,
        HashBlob(hash),
        i64::from(record.format_version),
        now_sql,
    ])
    .map_err(|e| {
        map_constraint(e, || {
            StorageError::Invalid(format!("diagram {} already exists", record.id))
        })
    })?;
    record.updated_at_millis = now;
    Ok(record)
}

/// Fail with [`StorageError::UnknownDiagram`] unless the diagram has a row.
fn require_diagram(conn: &Connection, diagram_id: DiagramId) -> Result<()> {
    let mut stmt = conn
        .prepare_cached("SELECT 1 FROM diagram WHERE id = ?1")
        .map_err(map_sql_err)?;
    stmt.query_row(params![UuidBlob(diagram_id.as_uuid())], |row| {
        row.get::<_, i64>(0)
    })
    .optional()
    .map_err(map_sql_err)?
    .ok_or(StorageError::UnknownDiagram {
        diagram: diagram_id,
    })?;
    Ok(())
}

/// Whether `diagram_command_receipt` already holds a row for `key` (skips
/// reading/decoding `result` blobs when only existence is needed).
fn receipt_exists(conn: &Connection, key: ReceiptKey) -> Result<bool> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT 1 FROM diagram_command_receipt
             WHERE diagram_id = ?1 AND actor_id = ?2 AND command_id = ?3",
        )
        .map_err(map_sql_err)?;
    let hit: Option<i64> = stmt
        .query_row(
            params![
                UuidBlob(key.diagram_id.as_uuid()),
                UuidBlob(key.actor_id.as_uuid()),
                UuidBlob(key.command_id.as_uuid())
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    Ok(hit.is_some())
}

/// The receipt recorded for `key`, if any.
fn read_receipt(conn: &Connection, key: ReceiptKey) -> Result<Option<ReceiptRecord>> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT request_hash, result FROM diagram_command_receipt
             WHERE diagram_id = ?1 AND actor_id = ?2 AND command_id = ?3",
        )
        .map_err(map_sql_err)?;
    let hit = stmt
        .query_row(
            params![
                UuidBlob(key.diagram_id.as_uuid()),
                UuidBlob(key.actor_id.as_uuid()),
                UuidBlob(key.command_id.as_uuid())
            ],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?)),
        )
        .optional()
        .map_err(map_sql_err)?;
    hit.map(|(request_hash, result_blob)| {
        Ok(ReceiptRecord {
            key,
            request_hash: bytes_to_hash(&request_hash, key.diagram_id, "request_hash")?,
            result: encoding::decode_result(&result_blob)?,
        })
    })
    .transpose()
}

/// Whether `diagram_event` still holds a row for the receipt's key.
fn event_exists(conn: &Connection, key: ReceiptKey) -> Result<bool> {
    let mut stmt = conn
        .prepare_cached(
            "SELECT 1 FROM diagram_event
             WHERE diagram_id = ?1 AND actor_id = ?2 AND command_id = ?3",
        )
        .map_err(map_sql_err)?;
    let hit: Option<i64> = stmt
        .query_row(
            params![
                UuidBlob(key.diagram_id.as_uuid()),
                UuidBlob(key.actor_id.as_uuid()),
                UuidBlob(key.command_id.as_uuid())
            ],
            |row| row.get(0),
        )
        .optional()
        .map_err(map_sql_err)?;
    Ok(hit.is_some())
}

/// The stored connection mapping of a diagram: `None` when no row is stored.
fn read_source_connections(
    conn: &Connection,
    diagram_id: DiagramId,
) -> Result<Option<SourceConnectionMapping>> {
    let mut statement = conn
        .prepare_cached(
            "SELECT source_id, connection_ref FROM diagram_source_connection
             WHERE diagram_id = ?1
             ORDER BY source_id",
        )
        .map_err(map_sql_err)?;
    let rows = statement
        .query_map(params![UuidBlob(diagram_id.as_uuid())], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(map_sql_err)?;
    let mut connections = std::collections::BTreeMap::new();
    for row in rows {
        let (source, connection_ref) = row.map_err(map_sql_err)?;
        connections.insert(
            SourceId::from(bytes_to_uuid(&source, "source_id", diagram_id)?),
            connection_ref,
        );
    }
    Ok((!connections.is_empty()).then_some(SourceConnectionMapping { connections }))
}

/// Replace a diagram's connection mapping wholesale, in the caller's
/// transaction.
fn write_source_connections(
    transaction: &rusqlite::Transaction<'_>,
    diagram_id: DiagramId,
    mapping: &SourceConnectionMapping,
) -> Result<()> {
    validate_source_connections(mapping)?;
    // The foreign key alone is not enough here: an empty mapping issues no
    // INSERT, so nothing would trip it for a diagram that does not exist.
    require_diagram(transaction, diagram_id)?;
    {
        let mut delete = transaction
            .prepare_cached("DELETE FROM diagram_source_connection WHERE diagram_id = ?1")
            .map_err(map_sql_err)?;
        delete
            .execute(params![UuidBlob(diagram_id.as_uuid())])
            .map_err(map_sql_err)?;
    }
    if !mapping.connections.is_empty() {
        let mut insert = transaction
            .prepare_cached(
                "INSERT INTO diagram_source_connection
                    (diagram_id, source_id, connection_ref)
                 VALUES (?1, ?2, ?3)",
            )
            .map_err(map_sql_err)?;
        let diag_blob = UuidBlob(diagram_id.as_uuid());
        for (source, connection_ref) in &mapping.connections {
            insert
                .execute(params![
                    diag_blob,
                    UuidBlob(source.as_uuid()),
                    connection_ref.as_str()
                ])
                .map_err(map_sql_err)?;
        }
    }
    Ok(())
}

fn revision_i64(revision: u64) -> Result<i64> {
    i64::try_from(revision).map_err(|_| {
        StorageError::Invalid(format!("revision {revision} exceeds the store's i64 range"))
    })
}

fn millis_i64(millis: u64) -> Result<i64> {
    i64::try_from(millis).map_err(|_| StorageError::Io("clock reading out of range".to_owned()))
}

fn u64_i64_back(value: i64, column: &'static str, diagram: DiagramId) -> Result<u64> {
    u64::try_from(value).map_err(|_| StorageError::Corrupt {
        diagram,
        reason: format!("{column} column holds a negative value"),
        backup: None,
    })
}

fn bytes_to_uuid(bytes: &[u8], column: &'static str, diagram: DiagramId) -> Result<uuid::Uuid> {
    bytes
        .try_into()
        .map(uuid::Uuid::from_bytes)
        .map_err(|_| StorageError::Corrupt {
            diagram,
            reason: format!("{column} column is not 16 UUID bytes"),
            backup: None,
        })
}

fn bytes_to_hash(bytes: &[u8], diagram: DiagramId, column: &'static str) -> Result<[u8; 32]> {
    bytes.try_into().map_err(|_| StorageError::Corrupt {
        diagram,
        reason: format!("{column} column is not 32 bytes"),
        backup: None,
    })
}

/// Map an open/connection error: a file that is not a database (or is
/// corrupt) is `Corrupt` and names the newest backup the *configured* ring
/// holds — a store kept with a larger or smaller ring than the default must
/// still be pointed at its own backups. Anything else is `Io`.
fn map_open_err(path: &Path, keep: u32) -> impl Fn(rusqlite::Error) -> StorageError + '_ {
    move |e| match &e {
        rusqlite::Error::SqliteFailure(code, message)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) =>
        {
            StorageError::Corrupt {
                diagram: DiagramId::from(uuid::Uuid::nil()),
                reason: format!(
                    "{} is not a usable database: {}",
                    path.display(),
                    message.as_deref().unwrap_or("unknown error")
                ),
                backup: newest_backup(path, keep),
            }
        }
        other => StorageError::Io(other.to_string()),
    }
}

fn map_sql_err(e: rusqlite::Error) -> StorageError {
    match &e {
        rusqlite::Error::SqliteFailure(code, message)
            if code.code == rusqlite::ErrorCode::DatabaseCorrupt =>
        {
            store_corrupt(format!(
                "database corruption reported: {}",
                message.as_deref().unwrap_or("unknown error")
            ))
        }
        other => StorageError::Io(other.to_string()),
    }
}

/// Map a constraint violation through a lazy error constructor (the caller
/// knows which insert it was).
fn map_constraint(e: rusqlite::Error, duplicate: impl FnOnce() -> StorageError) -> StorageError {
    match &e {
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation =>
        {
            duplicate()
        }
        other => StorageError::Io(other.to_string()),
    }
}

#[cfg(test)]
mod tests;
