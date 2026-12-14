//! SQLite-backed tests: the shared semantic suite over real files, plus
//! the file-level behaviors (backup files on disk, damaged-store refusal,
//! cross-connection concurrency, foreign-key cascade).

#![cfg(test)]

use crate::policy::{BackupPolicy, SnapshotPolicy};
use crate::records::{AppendBatch, ReceiveBatch};
use crate::replay::Structural;
use crate::sqlite::SqliteRepository;
use crate::testing::{self, SuiteHooks, TempDir};
use crate::traits::DiagramRepository;
use rusqlite::params;
use std::sync::Arc;

/// Hooks that drive the shared suite against a real SQLite file: the
/// row-surgery closures run raw SQL on a second connection (what a torn
/// write or bit rot looks like from outside the repository), and
/// `second_handle` opens another connection to the same file.
struct SqliteHarness {
    repo: Box<dyn DiagramRepository>,
    hooks: SuiteHooks<'static>,
    _dir: Arc<TempDir>,
}

fn harness() -> SqliteHarness {
    harness_with_policy(SnapshotPolicy::default())
}

fn harness_with_policy(policy: SnapshotPolicy) -> SqliteHarness {
    let dir = Arc::new(TempDir::new("suite"));
    let db = dir.db_path();
    let repo = SqliteRepository::open_with_config(
        db.clone(),
        testing::fixed_clock(),
        policy,
        BackupPolicy::default(),
        Arc::new(testing::RenameApplier),
    )
    .expect("open sqlite store");

    let surgery_db = db.clone();
    let truncator = move |id: sqlly_diagram_model::ids::DiagramId, count: u64| {
        let conn = rusqlite::Connection::open(&surgery_db).expect("surgery connection");
        let head: i64 = conn
            .query_row(
                "SELECT head_revision FROM diagram WHERE id = ?1",
                params![id.as_uuid().as_bytes().as_slice()],
                |row| row.get(0),
            )
            .expect("head");
        conn.execute(
            "DELETE FROM diagram_event WHERE diagram_id = ?1 AND revision > ?2",
            params![id.as_uuid().as_bytes().as_slice(), head - count as i64],
        )
        .expect("truncate tail");
    };

    let corruptor_db = db.clone();
    let corruptor = move |id: sqlly_diagram_model::ids::DiagramId, revision: u64| {
        let conn = rusqlite::Connection::open(&corruptor_db).expect("surgery connection");
        let mut blob: Vec<u8> = conn
            .query_row(
                "SELECT event FROM diagram_event WHERE diagram_id = ?1 AND revision = ?2",
                params![id.as_uuid().as_bytes().as_slice(), revision as i64],
                |row| row.get(0),
            )
            .expect("event blob");
        blob[0] ^= 0xFF;
        conn.execute(
            "UPDATE diagram_event SET event = ?3 WHERE diagram_id = ?1 AND revision = ?2",
            params![id.as_uuid().as_bytes().as_slice(), revision as i64, blob],
        )
        .expect("corrupt blob");
    };

    let holer_db = db.clone();
    let holer = move |id: sqlly_diagram_model::ids::DiagramId, revision: u64| {
        let conn = rusqlite::Connection::open(&holer_db).expect("surgery connection");
        conn.execute(
            "DELETE FROM diagram_event WHERE diagram_id = ?1 AND revision = ?2",
            params![id.as_uuid().as_bytes().as_slice(), revision as i64],
        )
        .expect("punch hole");
    };

    let hasher_db = db.clone();
    let hasher = move |id: sqlly_diagram_model::ids::DiagramId| {
        let conn = rusqlite::Connection::open(&hasher_db).expect("surgery connection");
        conn.execute(
            "UPDATE diagram SET snapshot_hash = ?2 WHERE id = ?1",
            params![id.as_uuid().as_bytes().as_slice(), [0xAA_u8; 32]],
        )
        .expect("corrupt snapshot hash");
    };

    let second_handle_db = db.clone();
    let hooks = SuiteHooks {
        fresh: Box::new(|| {
            let dir = Arc::new(TempDir::new("fresh"));
            let repo = SqliteRepository::open_with_config(
                dir.db_path(),
                testing::fixed_clock(),
                SnapshotPolicy::default(),
                BackupPolicy::default(),
                Arc::new(testing::RenameApplier),
            )
            .expect("fresh sqlite store");
            Box::new(LeakedTemp { repo, _dir: dir })
        }),
        fresh_with_policy: Box::new(move |policy| {
            let dir = Arc::new(TempDir::new("policy"));
            let repo = SqliteRepository::open_with_config(
                dir.db_path(),
                testing::fixed_clock(),
                policy,
                BackupPolicy::default(),
                Arc::new(testing::RenameApplier),
            )
            .expect("fresh sqlite store");
            Box::new(LeakedTemp { repo, _dir: dir })
        }),
        fresh_with_validator: Box::new(|validator| {
            let dir = Arc::new(TempDir::new("validator"));
            let first = SqliteRepository::open_with_config(
                dir.db_path(),
                testing::fixed_clock(),
                SnapshotPolicy::default(),
                BackupPolicy::default(),
                Arc::clone(&validator),
            )
            .expect("fresh sqlite store");
            let second = SqliteRepository::open_with_config(
                dir.db_path(),
                testing::fixed_clock(),
                SnapshotPolicy::default(),
                BackupPolicy::default(),
                validator,
            )
            .expect("second handle onto sqlite store");
            (
                Box::new(LeakedTemp {
                    repo: first,
                    _dir: Arc::clone(&dir),
                }),
                Box::new(LeakedTemp {
                    repo: second,
                    _dir: dir,
                }),
            )
        }),
        fresh_structural: Box::new(|| {
            let dir = Arc::new(TempDir::new("structural"));
            let repo = SqliteRepository::open_with_config(
                dir.db_path(),
                testing::fixed_clock(),
                SnapshotPolicy::default(),
                BackupPolicy::default(),
                Arc::new(Structural),
            )
            .expect("fresh sqlite store");
            Box::new(LeakedTemp { repo, _dir: dir })
        }),
        fresh_with_rejecting_validator: Box::new(|| {
            let dir = Arc::new(TempDir::new("rejecting"));
            let repo = SqliteRepository::open_with_config(
                dir.db_path(),
                testing::fixed_clock(),
                SnapshotPolicy::default(),
                BackupPolicy::default(),
                Arc::new(testing::RejectEverything),
            )
            .expect("fresh sqlite store");
            Box::new(LeakedTemp { repo, _dir: dir })
        }),
        second_handle: Box::new(move || {
            Box::new(
                SqliteRepository::open_with_config(
                    second_handle_db.clone(),
                    testing::fixed_clock(),
                    SnapshotPolicy::default(),
                    BackupPolicy::default(),
                    Arc::new(testing::RenameApplier),
                )
                .expect("another connection to the same store"),
            )
        }),
        rewind_head: {
            let rewriter_db = db.clone();
            Box::new(move |id: sqlly_diagram_model::ids::DiagramId, head: u64| {
                let conn = rusqlite::Connection::open(&rewriter_db).expect("surgery connection");
                conn.execute(
                    "UPDATE diagram SET head_revision = ?2 WHERE id = ?1",
                    params![id.as_uuid().as_bytes().as_slice(), head as i64],
                )
                .expect("rewind head");
            })
        },
        truncate_tail: Box::new(truncator),
        corrupt_event: Box::new(corruptor),
        punch_hole: Box::new(holer),
        corrupt_snapshot_hash: Box::new(hasher),
    };

    SqliteHarness {
        repo: Box::new(repo),
        hooks,
        _dir: dir,
    }
}

/// Keeps a fresh store's temp dir alive as long as the boxed repo is.
struct LeakedTemp {
    repo: SqliteRepository,
    _dir: Arc<TempDir>,
}

impl DiagramRepository for LeakedTemp {
    fn create(
        &self,
        record: crate::records::DiagramRecord,
        initial_document: &sqlly_diagram_model::document::Diagram,
    ) -> crate::error::Result<crate::records::DiagramRecord> {
        self.repo.create(record, initial_document)
    }
    fn open(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<crate::records::OpenedDiagram> {
        self.repo.open(id)
    }
    fn append(&self, batch: AppendBatch) -> crate::error::Result<crate::records::AppendOutcome> {
        self.repo.append(batch)
    }
    fn receive(&self, batch: ReceiveBatch) -> crate::error::Result<crate::records::ReceiveOutcome> {
        self.repo.receive(batch)
    }
    fn load_snapshot(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<crate::records::SnapshotRecord> {
        self.repo.load_snapshot(id)
    }
    fn snapshot_state(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<crate::records::SnapshotState> {
        self.repo.snapshot_state(id)
    }
    fn snapshot_now(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
        document: &sqlly_diagram_model::document::Diagram,
    ) -> crate::error::Result<crate::records::SnapshotRecord> {
        self.repo.snapshot_now(id, document)
    }
    fn rename(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
        new_name: &str,
    ) -> crate::error::Result<crate::records::DiagramRecord> {
        self.repo.rename(id, new_name)
    }
    fn clone_diagram_with_id(
        &self,
        source_id: sqlly_diagram_model::ids::DiagramId,
        new_id: sqlly_diagram_model::ids::DiagramId,
        new_name: &str,
        fresh_ids: bool,
    ) -> crate::error::Result<crate::records::DiagramRecord> {
        self.repo
            .clone_diagram_with_id(source_id, new_id, new_name, fresh_ids)
    }
    fn receipt(
        &self,
        key: crate::records::ReceiptKey,
    ) -> crate::error::Result<Option<crate::records::ReceiptRecord>> {
        self.repo.receipt(key)
    }
    fn load_view_state(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<Option<sqlly_diagram_model::view::PersonalView>> {
        self.repo.load_view_state(id)
    }
    fn save_view_state(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
        view: &sqlly_diagram_model::view::PersonalView,
    ) -> crate::error::Result<()> {
        self.repo.save_view_state(id, view)
    }
    fn delete_view_state(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<()> {
        self.repo.delete_view_state(id)
    }
    fn load_source_connections(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<Option<crate::records::SourceConnectionMapping>> {
        self.repo.load_source_connections(id)
    }
    fn save_source_connections(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
        mapping: &crate::records::SourceConnectionMapping,
    ) -> crate::error::Result<()> {
        self.repo.save_source_connections(id, mapping)
    }
    fn list(&self) -> crate::error::Result<Vec<crate::records::DiagramSummary>> {
        self.repo.list()
    }
    fn delete(&self, id: sqlly_diagram_model::ids::DiagramId) -> crate::error::Result<()> {
        self.repo.delete(id)
    }
    fn backups(&self) -> crate::error::Result<Vec<crate::records::BackupInfo>> {
        self.repo.backups()
    }
    fn record(
        &self,
        id: sqlly_diagram_model::ids::DiagramId,
    ) -> crate::error::Result<crate::records::DiagramRecord> {
        self.repo.record(id)
    }
}

// The shared semantic suite, over SQLite.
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

// SQLite-specific behaviors below.

#[test]
fn backup_ring_files_exist_on_disk() {
    let h = harness_with_policy(SnapshotPolicy {
        max_events: 2,
        max_event_bytes: 1 << 30,
    });
    let repo = h.repo.as_ref();
    let id = testing::next_diagram_id();
    let mut document = testing::suite_diagram(id, "files");
    repo.create(
        crate::records::DiagramRecord {
            id,
            name: "files".to_owned(),
            dialect: sqlly_diagram_model::dialect::Dialect::Postgres,
            head_revision: 0,
            snapshot_revision: 0,
            format_version: 1,
            updated_at_millis: 0,
        },
        &document,
    )
    .expect("create");
    for revision in 1..=7_u64 {
        testing::append_rename(
            repo,
            id,
            &mut document,
            revision,
            testing::actor(20),
            testing::command(revision),
            "f",
        );
    }
    let backups = repo.backups().expect("backups");
    // 7 events at max_events=2: compactions at 2, 4, 6 -> 3 backups.
    assert_eq!(backups.len(), 3);
    for (seq, info) in backups.iter().enumerate() {
        let path = info.path.as_ref().expect("sqlite backups are files");
        assert!(path.exists(), "backup {seq} must exist: {}", path.display());
        // Each is a real, openable database.
        let conn = rusqlite::Connection::open(path).expect("open backup");
        let tables: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name LIKE 'diagram%'",
                [],
                |row| row.get(0),
            )
            .expect("tables");
        assert_eq!(
            tables, 5,
            "a backup carries the four spec tables plus the source connection sidecar"
        );
    }
}

#[test]
fn corrupt_events_name_the_newest_backup() {
    let h = harness();
    let repo = h.repo.as_ref();
    let id = testing::next_diagram_id();
    let mut document = testing::suite_diagram(id, "hint");
    repo.create(
        crate::records::DiagramRecord {
            id,
            name: "hint".to_owned(),
            dialect: sqlly_diagram_model::dialect::Dialect::Postgres,
            head_revision: 0,
            snapshot_revision: 0,
            format_version: 1,
            updated_at_millis: 0,
        },
        &document,
    )
    .expect("create");
    for revision in 1..=3_u64 {
        testing::append_rename(
            repo,
            id,
            &mut document,
            revision,
            testing::actor(21),
            testing::command(revision),
            "h",
        );
    }
    // No backups yet: the corrupt error has no backup to offer.
    (h.hooks.corrupt_event)(id, 2);
    match repo.open(id) {
        Err(crate::error::StorageError::Corrupt { backup: None, .. }) => {}
        other => panic!("expected Corrupt without backup, got {other:?}"),
    }

    // Restore the blob (the XOR hook is its own inverse), then compact:
    // the compaction cuts a backup and prunes the event rows.
    (h.hooks.corrupt_event)(id, 2);
    let forced = repo
        .snapshot_now(id, &document)
        .expect("forced snapshot cuts a backup");
    assert_eq!(forced.revision, 3);

    // With a backup in the ring, a corrupt open offers it. The pruned
    // event rows are gone, so damage the snapshot hash column instead.
    (h.hooks.corrupt_snapshot_hash)(id);
    match repo.open(id) {
        Err(crate::error::StorageError::Corrupt {
            backup: Some(path), ..
        }) => assert!(path.exists()),
        other => panic!("expected Corrupt with backup hint, got {other:?}"),
    }
}

#[test]
fn a_file_that_is_not_a_database_is_refused() {
    let dir = TempDir::new("garbage");
    let db = dir.db_path();
    std::fs::write(&db, b"this is definitely not a SQLite database, just text").expect("write");
    match SqliteRepository::open(db, testing::fixed_clock()) {
        Err(crate::error::StorageError::Corrupt { reason, .. }) => {
            assert!(reason.contains("not a usable database"), "reason: {reason}");
        }
        Err(other) => panic!("expected Corrupt, got {other}"),
        Ok(_) => panic!("expected the garbage file to be refused"),
    }
}

#[test]
fn foreign_keys_cascade_on_the_store_level() {
    let h = harness();
    let repo = h.repo.as_ref();
    let id = testing::next_diagram_id();
    let document = testing::suite_diagram(id, "cascade");
    repo.create(
        crate::records::DiagramRecord {
            id,
            name: "cascade".to_owned(),
            dialect: sqlly_diagram_model::dialect::Dialect::Postgres,
            head_revision: 0,
            snapshot_revision: 0,
            format_version: 1,
            updated_at_millis: 0,
        },
        &document,
    )
    .expect("create");

    // The spec's ON DELETE CASCADE works: deleting the diagram row removes
    // the dependent rows even when written through raw SQL.
    let surgery = rusqlite::Connection::open(h._dir.db_path()).expect("surgery connection");
    surgery
        .execute(
            "DELETE FROM diagram WHERE id = ?1",
            params![id.as_uuid().as_bytes().as_slice()],
        )
        .expect("delete");
    let orphans: i64 = surgery
        .query_row("SELECT COUNT(*) FROM diagram_local_view", [], |row| {
            row.get(0)
        })
        .expect("count");
    assert_eq!(orphans, 0, "dependent rows must cascade");
}

#[test]
fn wal_journal_is_engaged() {
    let dir = TempDir::new("wal");
    let repo = SqliteRepository::open(dir.db_path(), testing::fixed_clock()).expect("open");
    let conn = repo.lock();
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal mode");
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    let foreign_keys: i64 = conn
        .query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        .expect("foreign keys");
    assert_eq!(foreign_keys, 1);
    let version: i32 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("user_version");
    assert_eq!(version, crate::sqlite::SCHEMA_VERSION);
}

#[test]
fn migration_is_idempotent_across_reopens() {
    let dir = TempDir::new("migrate");
    let db = dir.db_path();
    {
        let _repo = SqliteRepository::open(&db, testing::fixed_clock()).expect("first open");
    }
    // Reopen: the migration must not complain or duplicate tables.
    {
        let _repo = SqliteRepository::open(&db, testing::fixed_clock()).expect("second open");
    }
    let conn = rusqlite::Connection::open(&db).expect("reopen");
    let tables: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT name) FROM sqlite_master WHERE type = 'table' AND name LIKE 'diagram%'",
            [],
            |row| row.get(0),
        )
        .expect("tables");
    assert_eq!(
        tables, 5,
        "exactly the four spec tables plus the source connection sidecar"
    );
}

#[test]
fn two_connections_race_and_one_wins() {
    let dir = TempDir::new("race");
    let db = dir.db_path();
    let repo_a = Arc::new(SqliteRepository::open(&db, testing::fixed_clock()).expect("open a"));
    let repo_b = Arc::new(SqliteRepository::open(&db, testing::fixed_clock()).expect("open b"));
    let id = testing::next_diagram_id();
    let document = testing::suite_diagram(id, "race");
    repo_a
        .create(
            crate::records::DiagramRecord {
                id,
                name: "race".to_owned(),
                dialect: sqlly_diagram_model::dialect::Dialect::Postgres,
                head_revision: 0,
                snapshot_revision: 0,
                format_version: 1,
                updated_at_millis: 0,
            },
            &document,
        )
        .expect("create");

    let entity = *document.entities.keys().next().expect("entity");
    let barrier = Arc::new(std::sync::Barrier::new(2));
    let a_barrier = Arc::clone(&barrier);
    let b_barrier = Arc::clone(&barrier);
    let repo_a_thread = Arc::clone(&repo_a);
    let document_a = document.clone();
    let document_b = document.clone();
    let handle_a = std::thread::spawn(move || {
        a_barrier.wait();
        repo_a_thread.append(AppendBatch {
            diagram_id: id,
            expected_head: 0,
            entries: vec![testing::rename_event(
                id,
                1,
                testing::actor(30),
                testing::command(1),
                entity,
                "a",
            )],
            post_state: document_a,
        })
    });
    let repo_b_thread = Arc::clone(&repo_b);
    let handle_b = std::thread::spawn(move || {
        b_barrier.wait();
        repo_b_thread.append(AppendBatch {
            diagram_id: id,
            expected_head: 0,
            entries: vec![testing::rename_event(
                id,
                1,
                testing::actor(30),
                testing::command(2),
                entity,
                "b",
            )],
            post_state: document_b,
        })
    });
    let a = handle_a.join().expect("thread a");
    let b = handle_b.join().expect("thread b");
    let successes = [a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count();
    assert_eq!(
        successes, 1,
        "exactly one connection wins the head compare: a={a:?} b={b:?}"
    );
    let opened = repo_a.open(id).expect("open after race");
    assert_eq!(opened.record.head_revision, 1);
}

#[test]
fn snapshot_now_detects_concurrent_head_change() {
    let dir = TempDir::new("snap-race");
    let db = dir.db_path();
    let repo_a = SqliteRepository::open_with_config(
        &db,
        testing::fixed_clock(),
        SnapshotPolicy::default(),
        BackupPolicy::default(),
        Arc::new(testing::RenameApplier),
    )
    .expect("open a");
    let repo_b = SqliteRepository::open_with_config(
        &db,
        testing::fixed_clock(),
        SnapshotPolicy::default(),
        BackupPolicy::default(),
        Arc::new(testing::RenameApplier),
    )
    .expect("open b");
    let id = testing::next_diagram_id();
    let mut document = testing::suite_diagram(id, "snap-race");
    repo_a
        .create(
            crate::records::DiagramRecord {
                id,
                name: "snap-race".to_owned(),
                dialect: sqlly_diagram_model::dialect::Dialect::Postgres,
                head_revision: 0,
                snapshot_revision: 0,
                format_version: 1,
                updated_at_millis: 0,
            },
            &document,
        )
        .expect("create");
    testing::append_rename(
        &repo_a,
        id,
        &mut document,
        1,
        testing::actor(31),
        testing::command(1),
        "r1",
    );

    let mut doc_b = document.clone();
    match repo_a.snapshot_now_interleaved(id, &document, || {
        testing::append_rename(
            &repo_b,
            id,
            &mut doc_b,
            2,
            testing::actor(31),
            testing::command(2),
            "r2",
        );
    }) {
        Err(crate::error::StorageError::HeadConflict {
            expected: 1,
            actual: 2,
        }) => {}
        other => panic!("expected HeadConflict(1 -> 2), got {other:?}"),
    }
    let state = repo_a.snapshot_state(id).expect("snapshot_state");
    assert_eq!(state.head_revision, 2);
    assert_eq!(state.snapshot_revision, 0);
}

#[test]
fn reopen_500_table_diagram_within_budget() {
    use sqlly_diagram_model::{
        Area, AreaId, Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind,
        Diagram, Dialect, Entity, EntityId, EntityKind, LogicalPx, NameComparison, Note, NoteId,
        NoteStyle, Point, Provenance, Rect, Relationship, RelationshipId, RelationshipKind, Rgba8,
        Schema, SchemaId, Size, canonical_hash,
    };
    use std::collections::BTreeMap;
    use std::time::{Duration, Instant};
    use uuid::Uuid;

    const TABLE_COUNT: usize = 500;
    const COLS_PER_TABLE: usize = 10;
    const REL_COUNT: usize = 750;
    const SCHEMA_COUNT: usize = 10;

    let id = testing::next_diagram_id();
    let mut diagram = Diagram::new(id, "fixture-b-500-tables", Dialect::Postgres);

    let schema_ids: Vec<SchemaId> = (0..SCHEMA_COUNT)
        .map(|s| {
            let sid = SchemaId::from(Uuid::from_u128(0x5000_0000 + s as u128));
            diagram.schemas.insert(
                sid,
                Schema {
                    id: sid,
                    source: None,
                    name: format!("schema_{s}"),
                    comment: None,
                    comparison: NameComparison::from_dialect(Dialect::Postgres),
                },
            );
            sid
        })
        .collect();

    let mut entity_ids = Vec::with_capacity(TABLE_COUNT);
    let mut pk_cols = Vec::with_capacity(TABLE_COUNT);
    let mut fk_cols = Vec::with_capacity(TABLE_COUNT);

    for t in 0..TABLE_COUNT {
        let eid = EntityId::from(Uuid::from_u128(0x5001_0000 + t as u128));
        let sid = schema_ids[t % SCHEMA_COUNT];
        let mut columns = Vec::with_capacity(COLS_PER_TABLE);
        let mut column_data = BTreeMap::new();
        for c in 0..COLS_PER_TABLE {
            let cid = ColumnId::from(Uuid::from_u128(
                0x5002_0000 + (t * COLS_PER_TABLE + c) as u128,
            ));
            let (name, norm, raw, nullable) = match c {
                0 => ("id".to_owned(), "bigint".into(), "int8".into(), false),
                1 => ("parent_id".to_owned(), "bigint".into(), "int8".into(), true),
                2 => (
                    "code".to_owned(),
                    "varchar".into(),
                    "varchar(64)".into(),
                    false,
                ),
                _ => (format!("col_{c}"), "text".into(), "text".into(), c % 2 == 1),
            };
            columns.push(cid);
            column_data.insert(
                cid,
                Column {
                    id: cid,
                    name,
                    ordinal: c as u32,
                    normalized_type: norm,
                    raw_type: raw,
                    length: if c == 2 { Some(64) } else { None },
                    precision: None,
                    scale: None,
                    nullable,
                    default: None,
                    generation: None,
                    collation: None,
                    comment: if c == 0 {
                        Some(format!("Primary key for table_{t}"))
                    } else {
                        None
                    },
                },
            );
        }
        let pk_id = ConstraintId::from(Uuid::from_u128(0x5003_0000 + t as u128));
        let pk_col = columns[0];
        let fk_col = columns[1];
        let mut constraints = BTreeMap::new();
        constraints.insert(
            pk_id,
            Constraint {
                id: pk_id,
                kind: ConstraintKind::PrimaryKey,
                columns: vec![pk_col],
                name: Some(format!("table_{t}_pkey")),
                expression: None,
                enforcement: Default::default(),
            },
        );
        diagram.entities.insert(
            eid,
            Entity {
                id: eid,
                schema: sid,
                kind: EntityKind::Table,
                name: format!("table_{t}"),
                columns,
                column_data,
                constraints,
                indexes: BTreeMap::new(),
                comment: Some(format!("Fixture B table {t}")),
                definition: None,
                source_identity: None,
            },
        );
        diagram.layout.positions.insert(
            eid,
            Point {
                x: LogicalPx(((t % 25) as i64) * 320 * 16),
                y: LogicalPx(((t / 25) as i64) * 280 * 16),
            },
        );
        diagram.layout.sizes.insert(
            eid,
            Size {
                w: LogicalPx(220 * 16),
                h: LogicalPx(240 * 16),
            },
        );
        diagram.layout.z_order.push(eid);
        entity_ids.push(eid);
        pk_cols.push(pk_col);
        fk_cols.push(fk_col);
    }

    for r in 0..REL_COUNT {
        let src = (r * 7 + 1) % TABLE_COUNT;
        let mut dst = (r * 13 + 3) % TABLE_COUNT;
        if src == dst {
            dst = (dst + 1) % TABLE_COUNT;
        }
        let rid = RelationshipId::from(Uuid::from_u128(0x5004_0000 + r as u128));
        diagram.relationships.insert(
            rid,
            Relationship {
                id: rid,
                source_entity: entity_ids[src],
                target_entity: entity_ids[dst],
                column_pairs: vec![(fk_cols[src], pk_cols[dst])],
                kind: RelationshipKind::ForeignKey,
                cardinality: Cardinality::OneToMany,
                on_delete: None,
                on_update: None,
                provenance: Provenance::UserCreated,
                constraint_name: Some(format!("fk_table_{src}_to_{dst}_{r}")),
            },
        );
    }

    for a in 0..SCHEMA_COUNT {
        let aid = AreaId::from(Uuid::from_u128(0x5005_0000 + a as u128));
        let members: Vec<EntityId> = entity_ids
            .iter()
            .enumerate()
            .filter(|(idx, _)| idx % SCHEMA_COUNT == a)
            .map(|(_, eid)| *eid)
            .collect();
        diagram.areas.insert(
            aid,
            Area {
                id: aid,
                parent: None,
                name: format!("Domain {a}"),
                color: Rgba8::NEUTRAL,
                members,
                rect: Rect {
                    origin: Point {
                        x: LogicalPx((a as i64) * 800 * 16),
                        y: LogicalPx(0),
                    },
                    size: Size {
                        w: LogicalPx(760 * 16),
                        h: LogicalPx(1200 * 16),
                    },
                },
                collapsed: false,
            },
        );
    }

    for (n, &anchored_entity) in entity_ids.iter().enumerate().take(20) {
        let nid = NoteId::from(Uuid::from_u128(0x5006_0000 + n as u128));
        diagram.notes.insert(
            nid,
            Note {
                id: nid,
                text: format!("Architecture note {n}"),
                anchor: Some(sqlly_diagram_model::NoteAnchor::Entity(anchored_entity)),
                style: NoteStyle::default(),
                rect: Rect {
                    origin: Point {
                        x: LogicalPx((n as i64) * 200 * 16),
                        y: LogicalPx(-160 * 16),
                    },
                    size: Size {
                        w: LogicalPx(180 * 16),
                        h: LogicalPx(80 * 16),
                    },
                },
            },
        );
    }

    let expected_hash = canonical_hash(&diagram);
    let dir = TempDir::new("perf-500-tables");
    let db = dir.db_path();

    let t_create = Instant::now();
    {
        let repo = SqliteRepository::open(&db, testing::fixed_clock()).expect("open for create");
        repo.create(
            crate::records::DiagramRecord {
                id,
                name: "fixture-b-500-tables".to_owned(),
                dialect: Dialect::Postgres,
                head_revision: 0,
                snapshot_revision: 0,
                format_version: 1,
                updated_at_millis: 0,
            },
            &diagram,
        )
        .expect("create 500-table diagram");
    }
    let create_dur = t_create.elapsed();

    let db_bytes = std::fs::metadata(&db).map(|m| m.len()).unwrap_or(0);

    // Cold reopen: fresh SqliteRepository handle + full diagram open + hash check.
    let t_reopen_total = Instant::now();
    let t_db_open = Instant::now();
    let repo = SqliteRepository::open(&db, testing::fixed_clock()).expect("reopen sqlite db");
    let db_open_dur = t_db_open.elapsed();

    let t_diagram_open = Instant::now();
    let opened = repo.open(id).expect("open 500-table diagram");
    let diagram_open_dur = t_diagram_open.elapsed();
    let reopen_total_dur = t_reopen_total.elapsed();

    let t_snapshot = Instant::now();
    let snapshot = repo
        .load_snapshot(id)
        .expect("load_snapshot 500-table diagram");
    let snapshot_dur = t_snapshot.elapsed();

    assert_eq!(opened.document.entities.len(), TABLE_COUNT);
    assert_eq!(
        opened
            .document
            .entities
            .values()
            .map(|e| e.columns.len())
            .sum::<usize>(),
        TABLE_COUNT * COLS_PER_TABLE
    );
    assert_eq!(opened.document.relationships.len(), REL_COUNT);
    assert_eq!(opened.document.areas.len(), SCHEMA_COUNT);
    assert_eq!(opened.document.notes.len(), 20);
    assert_eq!(canonical_hash(&opened.document), expected_hash);
    assert_eq!(opened.document, diagram);
    assert_eq!(snapshot.revision, 0);
    assert_eq!(canonical_hash(&snapshot.document), expected_hash);

    println!(
        "[PERF] sqlite_500_tables entities={TABLE_COUNT} columns={} relationships={REL_COUNT} areas={SCHEMA_COUNT} notes=20 | create={:.2}ms | db_open={:.2}ms diagram_open={:.2}ms reopen_total={:.2}ms | load_snapshot={:.2}ms | db_bytes={db_bytes}",
        TABLE_COUNT * COLS_PER_TABLE,
        create_dur.as_secs_f64() * 1_000.0,
        db_open_dur.as_secs_f64() * 1_000.0,
        diagram_open_dur.as_secs_f64() * 1_000.0,
        reopen_total_dur.as_secs_f64() * 1_000.0,
        snapshot_dur.as_secs_f64() * 1_000.0,
    );

    // Spec §14 budget: 500-table local SQLite reopen <= 1s (asserted in release).
    if !cfg!(debug_assertions) {
        assert!(
            reopen_total_dur <= Duration::from_secs(1),
            "500-table SQLite reopen exceeded 1s Spec §14 budget: {reopen_total_dur:?}"
        );
    }
}
