//! Shared semantic suite: every test here runs unchanged against the memory
//! repository and the SQLite adapter (Spec §12 semantics, once).
//!
//! Backends supply the repository plus hooks for the two things the trait
//! deliberately cannot express: simulating torn writes / bit rot on the
//! underlying rows, and building a second independent handle onto the same
//! store for the concurrency tests.

#![cfg(test)]

use crate::clock::FixedClock;
use crate::error::StorageError;
use crate::policy::SnapshotPolicy;
use crate::records::{
    AcceptedEvent, AppendBatch, DiagramRecord, ReceiptKey, ReceiveBatch, ReceiveOutcome,
    SourceConnectionMapping,
};
use crate::replay::ReplayValidator;
use crate::traits::DiagramRepository;
use sqlly_diagram_model::dialect::{Dialect, NameComparison};
use sqlly_diagram_model::document::{
    Column, Diagram, Entity, EntityKind, Schema, SourceCapabilities, SourceDescriptor,
};
use sqlly_diagram_model::ids::{
    ActorId, ColumnId, CommandId, DiagramId, EntityId, SchemaId, SourceId,
};
use sqlly_diagram_model::view::PersonalView;
use sqlly_diagram_protocol::uuid as wire_uuid;
use sqlly_diagram_protocol::wire;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Barrier};
use uuid::Uuid;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// A temp directory reclaimed on drop (std only: the crate takes no
/// `tempfile` dependency). Shared by the SQLite file tests and the
/// atomic-write tests.
pub(crate) struct TempDir(PathBuf);

impl TempDir {
    pub(crate) fn new(label: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "sqlly-diagram-storage-{}-{}-{}",
            label,
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    /// The directory itself.
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.0
    }

    /// The store path for a SQLite-backed test.
    #[cfg(feature = "sqlite")]
    pub(crate) fn db_path(&self) -> std::path::PathBuf {
        self.0.join("diagrams.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Factory producing a fresh store with an explicit replay validator and a
/// second independent handle onto that same store.
pub(crate) type ValidatorFactory<'a> = Box<
    dyn Fn(Arc<dyn ReplayValidator>) -> (Box<dyn DiagramRepository>, Box<dyn DiagramRepository>)
        + 'a,
>;

/// Backend hooks for the store-under-test.
pub(crate) struct SuiteHooks<'a> {
    /// Fresh empty store (default policies, the suite's applying validator
    /// — the engine-backed reducer's stand-in).
    pub fresh: Box<dyn Fn() -> Box<dyn DiagramRepository> + 'a>,
    /// Fresh empty store with an explicit snapshot policy.
    pub fresh_with_policy: Box<dyn Fn(SnapshotPolicy) -> Box<dyn DiagramRepository> + 'a>,
    /// Fresh empty store with an explicit replay validator, and a second
    /// independent handle onto that same store.
    pub fresh_with_validator: ValidatorFactory<'a>,
    /// Fresh empty store with the storage-only structural validator (no
    /// reducer wired): open replays for contiguity but cannot mutate state.
    pub fresh_structural: Box<dyn Fn() -> Box<dyn DiagramRepository> + 'a>,
    /// Fresh empty store whose replay validator rejects everything.
    pub fresh_with_rejecting_validator: Box<dyn Fn() -> Box<dyn DiagramRepository> + 'a>,
    /// A second independent handle onto the same underlying store as the
    /// most recently created repo from `fresh` / `fresh_with_policy`.
    pub second_handle: Box<dyn Fn() -> Box<dyn DiagramRepository> + 'a>,
    /// Set `head_revision` without touching event rows (a torn head
    /// update: the log outlives the recorded head).
    pub rewind_head: Box<dyn Fn(DiagramId, u64) + 'a>,
    /// Drop the last `count` event rows but leave `head_revision` (torn
    /// write).
    pub truncate_tail: Box<dyn Fn(DiagramId, u64) + 'a>,
    /// Flip bytes in one event blob.
    pub corrupt_event: Box<dyn Fn(DiagramId, u64) + 'a>,
    /// Delete one middle event row, keeping later rows (log hole).
    pub punch_hole: Box<dyn Fn(DiagramId, u64) + 'a>,
    /// Corrupt the stored snapshot hash column.
    pub corrupt_snapshot_hash: Box<dyn Fn(DiagramId) + 'a>,
}

/// Namespaced per-suite state: unique diagram ids without RNG.
static NEXT_ID: AtomicU64 = AtomicU64::new(0x5757_0000);

/// A unique diagram id for a suite scenario.
pub(crate) fn next_diagram_id() -> DiagramId {
    DiagramId::from(Uuid::from_u128(
        NEXT_ID.fetch_add(1, Ordering::SeqCst) as u128
    ))
}

/// A minimal valid document: one schema, one table, one column.
pub(crate) fn suite_diagram(id: DiagramId, name: &str) -> Diagram {
    let mut diagram = Diagram::new(id, name, Dialect::Postgres);
    let schema_id = SchemaId::from(Uuid::from_u128(0xA001));
    let entity_id = EntityId::from(Uuid::from_u128(0xB001));
    let column_id = ColumnId::from(Uuid::from_u128(0xC001));
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: "public".to_owned(),
            comment: None,
            comparison: NameComparison::from_dialect(Dialect::Postgres),
        },
    );
    let column = Column {
        id: column_id,
        name: "id".to_owned(),
        ordinal: 0,
        normalized_type: "bigint".to_owned(),
        raw_type: "bigint".to_owned(),
        length: None,
        precision: None,
        scale: None,
        nullable: false,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    };
    diagram.entities.insert(
        entity_id,
        Entity {
            id: entity_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: "users".to_owned(),
            columns: vec![column_id],
            column_data: [(column_id, column)].into_iter().collect(),
            constraints: Default::default(),
            indexes: Default::default(),
            comment: None,
            definition: None,
            source_identity: None,
        },
    );
    diagram
}

/// One accepted `RenameEntity` event with its receipt row.
pub(crate) fn rename_event(
    diagram_id: DiagramId,
    revision: u64,
    actor_id: ActorId,
    command_id: CommandId,
    entity: EntityId,
    new_name: &str,
) -> AcceptedEvent {
    let operation = wire::Operation {
        kind: Some(wire::operation::Kind::RenameEntity(wire::RenameEntity {
            entity_id: wire_uuid::uuid_to_bytes(entity.as_uuid()),
            name: new_name.to_owned(),
        })),
    };
    let event = wire::CommittedBatch {
        revision,
        command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
        actor_id: wire_uuid::uuid_to_bytes(actor_id.as_uuid()),
        operations: vec![operation.clone()],
        state_hash: wire_uuid::hash_to_bytes(&[0; 32]),
    };
    let request_hash = crate::encoding::request_hash(&wire::CommandBatch {
        diagram_id: wire_uuid::uuid_to_bytes(diagram_id.as_uuid()),
        command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
        base_revision: revision - 1,
        operations: vec![operation],
        preconditions: vec![],
    });
    AcceptedEvent {
        event,
        request_hash,
        result: wire::CommandResult {
            command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
            revision,
            result: Some(wire::command_result::Result::Accepted(true)),
        },
    }
}

/// The test-side reducer: applies a rename event's operation to the
/// document (what the engine would do in production).
fn apply_rename(document: &mut Diagram, event: &wire::CommittedBatch) {
    for operation in &event.operations {
        if let Some(wire::operation::Kind::RenameEntity(rename)) = &operation.kind {
            let entity_id = EntityId::from(
                wire_uuid::uuid_from_bytes(&rename.entity_id, "entity_id").expect("valid id"),
            );
            if let Some(entity) = document.entities.get_mut(&entity_id) {
                entity.name = rename.name.clone();
            }
        }
    }
}

pub(crate) fn actor(n: u64) -> ActorId {
    ActorId::from(Uuid::from_u128(0xA000 + n as u128))
}

pub(crate) fn command(n: u64) -> CommandId {
    CommandId::from(Uuid::from_u128(0xC000 + n as u128))
}

fn record_for(id: DiagramId, name: &str) -> DiagramRecord {
    DiagramRecord {
        id,
        name: name.to_owned(),
        dialect: Dialect::Postgres,
        head_revision: 0,
        snapshot_revision: 0,
        format_version: 1,
        updated_at_millis: 0,
    }
}

/// Append one rename event, advancing the document. Returns the outcome.
pub(crate) fn append_rename(
    repo: &dyn DiagramRepository,
    id: DiagramId,
    document: &mut Diagram,
    revision: u64,
    actor_id: ActorId,
    command_id: CommandId,
    new_name: &str,
) -> crate::records::AppendOutcome {
    let entity = *document.entities.keys().next().expect("entity");
    let event = rename_event(id, revision, actor_id, command_id, entity, new_name);
    apply_rename(document, &event.event);
    repo.append(AppendBatch {
        diagram_id: id,
        expected_head: revision - 1,
        entries: vec![event],
        post_state: document.clone(),
    })
    .unwrap_or_else(|e| panic!("append {revision}: {e}"))
}

// ---------------------------------------------------------------------------
// Suite cases
// ---------------------------------------------------------------------------

pub(crate) fn create_open_round_trip(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let document = suite_diagram(id, "trip");
    let record = repo
        .create(record_for(id, "trip"), &document)
        .expect("create");
    assert_eq!(record.head_revision, 0);

    let opened = repo.open(id).expect("open");
    assert_eq!(opened.document, document);
    assert_eq!(opened.replayed_events, 0);
    assert_eq!(opened.repair, None);
    assert_eq!(opened.record.head_revision, 0);
    assert_eq!(opened.snapshot.revision, 0);
    // A second open is identical (idempotent).
    let again = repo.open(id).expect("open again");
    assert_eq!(again.document, document);
}

pub(crate) fn unknown_diagram_is_reported(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    match repo.open(id) {
        Err(StorageError::UnknownDiagram { diagram }) => assert_eq!(diagram, id),
        other => panic!("expected UnknownDiagram, got {other:?}"),
    }
}

/// Append + replay determinism: two independent stores fed the same event
/// log open to identical canonical documents (Spec §12 replay).
pub(crate) fn append_replay_determinism(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "det");
    repo.create(record_for(id, "det"), &document)
        .expect("create");
    for revision in 1..=5_u64 {
        append_rename(
            repo,
            id,
            &mut document,
            revision,
            actor(1),
            command(revision),
            &format!("users_v{revision}"),
        );
    }
    let opened_a = repo.open(id).expect("open a");
    assert_eq!(opened_a.record.head_revision, 5);
    assert_eq!(opened_a.replayed_events, 5);
    assert_eq!(opened_a.document, document);

    // A second, independent store replays to the same canonical document.
    let repo_b = (hooks.fresh)();
    let mut document_b = suite_diagram(id, "det");
    repo_b
        .create(record_for(id, "det"), &document_b)
        .expect("create b");
    for revision in 1..=5_u64 {
        append_rename(
            repo_b.as_ref(),
            id,
            &mut document_b,
            revision,
            actor(1),
            command(revision),
            &format!("users_v{revision}"),
        );
    }
    let opened_b = repo_b.open(id).expect("open b");
    assert_eq!(
        sqlly_diagram_model::canonical_hash(&opened_a.document),
        sqlly_diagram_model::canonical_hash(&opened_b.document),
        "both stores must replay to the same canonical document"
    );
    assert_eq!(opened_a.record.head_revision, opened_b.record.head_revision);
    assert_eq!(opened_a.document, opened_b.document);
}

pub(crate) fn head_conflict_is_reported(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "race");
    repo.create(record_for(id, "race"), &document)
        .expect("create");

    let other = (hooks.second_handle)();
    // Sequential: the second writer still believes head is 0.
    append_rename(
        repo,
        id,
        &mut document,
        1,
        actor(9),
        command(1001),
        "from_a",
    );
    let entity = *document.entities.keys().next().expect("entity");
    match other.append(AppendBatch {
        diagram_id: id,
        expected_head: 0,
        entries: vec![rename_event(
            id,
            1,
            actor(9),
            command(1002),
            entity,
            "from_b",
        )],
        post_state: document.clone(),
    }) {
        Err(StorageError::HeadConflict { expected, actual }) => {
            assert_eq!((expected, actual), (0, 1));
        }
        other => panic!("expected HeadConflict, got {other:?}"),
    }

    // Concurrent: two writers race at the same expected head; exactly one
    // commits, the store stays consistent either way.
    let repo_l = (hooks.second_handle)();
    let repo_r = (hooks.second_handle)();
    let barrier = Arc::new(Barrier::new(2));
    let barrier_l = Arc::clone(&barrier);
    let barrier_r = Arc::clone(&barrier);
    let doc_l = document.clone();
    let doc_r = document.clone();
    let handle_l = std::thread::spawn(move || {
        barrier_l.wait();
        repo_l.append(AppendBatch {
            diagram_id: id,
            expected_head: 1,
            entries: vec![rename_event(id, 2, actor(8), command(2001), entity, "l")],
            post_state: doc_l,
        })
    });
    let handle_r = std::thread::spawn(move || {
        barrier_r.wait();
        repo_r.append(AppendBatch {
            diagram_id: id,
            expected_head: 1,
            entries: vec![rename_event(id, 2, actor(8), command(2002), entity, "r")],
            post_state: doc_r,
        })
    });
    let left = handle_l.join().expect("left thread");
    let right = handle_r.join().expect("right thread");
    let successes = [left.is_ok(), right.is_ok()]
        .iter()
        .filter(|ok| **ok)
        .count();
    assert_eq!(
        successes, 1,
        "exactly one racer commits: left={left:?} right={right:?}"
    );

    let opened = repo.open(id).expect("open after race");
    assert_eq!(opened.record.head_revision, 2);
    let receipt_l = repo
        .receipt(ReceiptKey {
            diagram_id: id,
            actor_id: actor(8),
            command_id: command(2001),
        })
        .expect("receipt l");
    let receipt_r = repo
        .receipt(ReceiptKey {
            diagram_id: id,
            actor_id: actor(8),
            command_id: command(2002),
        })
        .expect("receipt r");
    assert!(
        receipt_l.is_some() ^ receipt_r.is_some(),
        "exactly one of the two commands is recorded"
    );
}

pub(crate) fn receipt_dedupe(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let document = suite_diagram(id, "dedupe");
    repo.create(record_for(id, "dedupe"), &document)
        .expect("create");

    let event = rename_event(
        id,
        1,
        actor(2),
        command(42),
        *document.entities.keys().next().expect("entity"),
        "renamed",
    );
    let mut post = document.clone();
    apply_rename(&mut post, &event.event);

    let first = repo
        .receive(ReceiveBatch {
            diagram_id: id,
            expected_head: 0,
            entries: vec![event.clone()],
            post_state: post.clone(),
        })
        .expect("first receive");
    match first {
        ReceiveOutcome::Applied(outcome) => {
            assert_eq!(outcome.head_revision, 1);
            assert_eq!(outcome.events_written, 1);
        }
        ReceiveOutcome::Duplicate(..) => panic!("first receive must apply"),
    }

    // Redelivery: idempotent, nothing rewritten.
    let second = repo
        .receive(ReceiveBatch {
            diagram_id: id,
            expected_head: 1,
            entries: vec![event.clone()],
            post_state: post.clone(),
        })
        .expect("second receive");
    match second {
        ReceiveOutcome::Duplicate(receipts) => {
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].key.command_id, command(42));
            assert_eq!(receipts[0].request_hash, event.request_hash);
            assert_eq!(receipts[0].accepted_revision(), Some(1));
        }
        ReceiveOutcome::Applied(..) => panic!("redelivery must dedupe"),
    }

    let opened = repo.open(id).expect("open");
    assert_eq!(opened.record.head_revision, 1, "no event was written twice");
    assert_eq!(opened.replayed_events, 1);
    assert_eq!(opened.document, post);
}

pub(crate) fn partial_receive_is_rejected(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "partial");
    let entity = *document.entities.keys().next().expect("entity");
    repo.create(record_for(id, "partial"), &document)
        .expect("create");

    // Receive command 11 at revision 1.
    let first = rename_event(id, 1, actor(3), command(11), entity, "one");
    apply_rename(&mut document, &first.event);
    repo.receive(ReceiveBatch {
        diagram_id: id,
        expected_head: 0,
        entries: vec![first.clone()],
        post_state: document.clone(),
    })
    .expect("first receive");

    // A batch containing one fresh command and one already-received
    // command (with the same request_hash) is ambiguous: refuse, never reapply.
    let fresh = rename_event(id, 2, actor(3), command(12), entity, "two");
    let dup = first;
    match repo.receive(ReceiveBatch {
        diagram_id: id,
        expected_head: 1,
        entries: vec![fresh, dup],
        post_state: document.clone(),
    }) {
        Err(StorageError::PartialReceive { .. }) => {}
        other => panic!("expected PartialReceive, got {other:?}"),
    }
    // Nothing from the refused batch landed.
    assert_eq!(repo.record(id).expect("record").head_revision, 1);
}

pub(crate) fn receive_rejects_receipt_hash_mismatch(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "hash-mismatch");
    let entity = *document.entities.keys().next().expect("entity");
    repo.create(record_for(id, "hash-mismatch"), &document)
        .expect("create");

    let first = rename_event(id, 1, actor(3), command(19), entity, "one");
    apply_rename(&mut document, &first.event);
    repo.receive(ReceiveBatch {
        diagram_id: id,
        expected_head: 0,
        entries: vec![first],
        post_state: document.clone(),
    })
    .expect("first receive");

    // Same (actor, command) redelivered with different request content.
    let altered = rename_event(id, 1, actor(3), command(19), entity, "different");
    match repo.receive(ReceiveBatch {
        diagram_id: id,
        expected_head: 0,
        entries: vec![altered],
        post_state: document.clone(),
    }) {
        Err(StorageError::ReceiptHashMismatch {
            actor_id,
            command_id,
        }) => {
            assert_eq!(actor_id, actor(3));
            assert_eq!(command_id, command(19));
        }
        other => panic!("expected ReceiptHashMismatch, got {other:?}"),
    }
    assert_eq!(repo.record(id).expect("record").head_revision, 1);
}

pub(crate) fn append_rejects_duplicate_command(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "dup");
    repo.create(record_for(id, "dup"), &document)
        .expect("create");

    append_rename(repo, id, &mut document, 1, actor(4), command(77), "once");

    // Same (actor, command), different revision: still a duplicate.
    let mut replay = rename_event(
        id,
        2,
        actor(4),
        command(77),
        *document.entities.keys().next().expect("entity"),
        "twice",
    );
    replay.event.revision = 2;
    match repo.append(AppendBatch {
        diagram_id: id,
        expected_head: 1,
        entries: vec![replay],
        post_state: document.clone(),
    }) {
        Err(StorageError::DuplicateCommand { command: hit, .. }) => {
            assert_eq!(hit, command(77_u64));
        }
        other => panic!("expected DuplicateCommand, got {other:?}"),
    }
}

/// Count threshold: the default policy compacts at 100 events.
pub(crate) fn snapshot_count_threshold(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "threshold");
    repo.create(record_for(id, "threshold"), &document)
        .expect("create");

    for revision in 1..=99_u64 {
        let outcome = append_rename(
            repo,
            id,
            &mut document,
            revision,
            actor(5),
            command(revision),
            "n",
        );
        assert!(
            outcome.snapshot.is_none(),
            "no compaction before 100 events (tripped at {revision})"
        );
    }
    let state = repo.snapshot_state(id).expect("state");
    assert_eq!(state.events_since_snapshot, 99);
    assert!(!state.would_trigger(&SnapshotPolicy::default()));

    // The 100th event crosses the line and compacts in the same transaction.
    let outcome = append_rename(repo, id, &mut document, 100, actor(5), command(100), "n");
    let taken = outcome.snapshot.expect("compaction at 100 events");
    assert_eq!(taken.revision, 100);
    assert_eq!(taken.pruned_events, 100);

    let state = repo.snapshot_state(id).expect("state");
    assert_eq!(state.snapshot_revision, 100);
    assert_eq!(state.head_revision, 100);
    assert_eq!(state.events_since_snapshot, 0);
    assert_eq!(state.event_bytes_since_snapshot, 0);

    // Open replays nothing: the snapshot is already at head.
    let opened = repo.open(id).expect("open");
    assert_eq!(opened.replayed_events, 0);
    assert_eq!(opened.snapshot.revision, 100);
    assert_eq!(
        sqlly_diagram_model::canonical_hash(&opened.document),
        sqlly_diagram_model::canonical_hash(&document),
        "snapshot-at-head open matches the post-batch state"
    );
}

/// Byte threshold: a policy with a tiny byte budget compacts on size, not
/// count.
pub(crate) fn snapshot_byte_threshold(hooks: &SuiteHooks) {
    let repo = (hooks.fresh_with_policy)(SnapshotPolicy {
        max_events: 1_000_000,
        max_event_bytes: 512,
    });
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "bytes");
    repo.create(record_for(id, "bytes"), &document)
        .expect("create");

    let mut tripped_at = None;
    for revision in 1..=20_u64 {
        let outcome = append_rename(
            repo.as_ref(),
            id,
            &mut document,
            revision,
            actor(6),
            command(revision),
            "payload",
        );
        if outcome.snapshot.is_some() {
            tripped_at = Some(revision);
            break;
        }
    }
    let tripped_at = tripped_at.expect("a 512-byte budget trips well before 20 events");
    assert!(
        tripped_at < 20,
        "byte budget must trip before any count budget"
    );
    let state = repo.snapshot_state(id).expect("state");
    assert_eq!(state.event_bytes_since_snapshot, 0);
    assert_eq!(state.snapshot_revision, tripped_at);
}

/// Compaction writes a snapshot; receipts survive the pruning (Spec §12).
pub(crate) fn receipts_survive_compaction(hooks: &SuiteHooks) {
    let repo = (hooks.fresh_with_policy)(SnapshotPolicy {
        max_events: 3,
        max_event_bytes: 1 << 30,
    });
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "survive");
    repo.create(record_for(id, "survive"), &document)
        .expect("create");

    for revision in 1..=4_u64 {
        append_rename(
            repo.as_ref(),
            id,
            &mut document,
            revision,
            actor(7),
            command(revision),
            "s",
        );
    }

    // Compaction ran at revision 3; the pruned commands still dedupe.
    for revision in 1..=4_u64 {
        let record = repo
            .receipt(ReceiptKey {
                diagram_id: id,
                actor_id: actor(7),
                command_id: command(revision),
            })
            .expect("receipt lookup")
            .unwrap_or_else(|| panic!("receipt {revision} must survive compaction"));
        assert_eq!(record.accepted_revision(), Some(revision));
    }

    // A redelivery of a pruned command is still a duplicate, not a reapply.
    let pruned = rename_event(
        id,
        1,
        actor(7),
        command(1),
        *document.entities.keys().next().expect("entity"),
        "s",
    );
    match repo.receive(ReceiveBatch {
        diagram_id: id,
        expected_head: 4,
        entries: vec![pruned],
        post_state: document,
    }) {
        Ok(ReceiveOutcome::Duplicate(_)) => {}
        other => panic!("pruned receipt must still dedupe: {other:?}"),
    }
}

pub(crate) fn backup_rotation(hooks: &SuiteHooks) {
    // A tiny event budget: every 2 events compact and cut one backup.
    let repo = (hooks.fresh_with_policy)(SnapshotPolicy {
        max_events: 2,
        max_event_bytes: 1 << 30,
    });
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "rotate");
    repo.create(record_for(id, "rotate"), &document)
        .expect("create");

    for revision in 1..=11_u64 {
        append_rename(
            repo.as_ref(),
            id,
            &mut document,
            revision,
            actor(10),
            command(revision),
            "r",
        );
    }

    let backups = repo.backups().expect("backups");
    assert_eq!(
        backups.len(),
        5,
        "rolling ring caps at the policy's keep (5)"
    );
    let seqs: std::collections::BTreeSet<u32> = backups.iter().map(|b| b.seq).collect();
    assert_eq!(seqs.len(), 5, "ring slots are distinct");
    assert!(backups.iter().all(|b| b.taken_at_millis > 0));
}

/// A torn head update (head row lost while events survived) repairs
/// forward: the head advances to the last contiguous, validated event.
pub(crate) fn open_repair_advances_head(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "forward");
    repo.create(record_for(id, "forward"), &document)
        .expect("create");
    for revision in 1..=5_u64 {
        append_rename(
            repo,
            id,
            &mut document,
            revision,
            actor(18),
            command(revision),
            &format!("f{revision}"),
        );
    }

    (hooks.rewind_head)(id, 2);

    let opened = repo.open(id).expect("open repairs a stale head");
    let repair = opened.repair.expect("repair recorded");
    assert_eq!(
        repair.rolled_back_to, 5,
        "head advances to the last validated event"
    );
    assert_eq!(
        repair.lost_event_count, 0,
        "no events were lost in a forward repair"
    );
    assert_eq!(opened.record.head_revision, 5);
    assert_eq!(opened.replayed_events, 5);
    // A backup was cut before the repair touched anything.
    assert_eq!(repo.backups().expect("backups").len(), 1);
    // The store is consistent afterwards.
    let again = repo.open(id).expect("reopen");
    assert_eq!(again.repair, None);
    assert_eq!(again.record.head_revision, 5);
}

/// Torn write: rows fell off the tail; open rolls the head back after
/// cutting a backup.
pub(crate) fn open_repair_truncated_tail(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "torn");
    repo.create(record_for(id, "torn"), &document)
        .expect("create");
    for revision in 1..=5_u64 {
        append_rename(
            repo,
            id,
            &mut document,
            revision,
            actor(11),
            command(revision),
            &format!("t{revision}"),
        );
    }
    assert!(repo.backups().expect("backups").is_empty());

    (hooks.truncate_tail)(id, 2);

    let opened = repo.open(id).expect("open repairs a truncated tail");
    let repair = opened.repair.expect("repair recorded");
    assert_eq!(repair.rolled_back_to, 3);
    assert_eq!(repair.lost_event_count, 2);
    assert_eq!(opened.record.head_revision, 3);
    assert_eq!(opened.replayed_events, 3);
    let entity = *opened.document.entities.keys().next().expect("entity");
    assert_eq!(
        opened.document.entities.get(&entity).expect("entity").name,
        "t3"
    );

    // The repair cut a backup before touching anything.
    assert_eq!(repo.backups().expect("backups").len(), 1);

    // The repaired store opens cleanly afterwards.
    let again = repo.open(id).expect("reopen");
    assert_eq!(again.repair, None);
    assert_eq!(again.record.head_revision, 3);

    // And the rolled-back head is the real head: a new append at 3 lands.
    let mut resumed = again.document;
    append_rename(
        repo,
        id,
        &mut resumed,
        4,
        actor(11),
        command(999_u64),
        "after_repair",
    );
}

/// Bit rot in an event blob: open fails, the store is not modified.
pub(crate) fn corrupt_event_fails_open(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "rot");
    repo.create(record_for(id, "rot"), &document)
        .expect("create");
    for revision in 1..=3_u64 {
        append_rename(
            repo,
            id,
            &mut document,
            revision,
            actor(12),
            command(revision),
            "c",
        );
    }

    (hooks.corrupt_event)(id, 2);

    match repo.open(id) {
        Err(StorageError::Corrupt {
            diagram, reason, ..
        }) => {
            assert_eq!(diagram, id);
            assert!(!reason.is_empty());
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    // Nothing was repaired or overwritten by the failed open.
    assert_eq!(repo.record(id).expect("record").head_revision, 3);
}

/// A hole mid-log is corruption, not a tail to trim.
pub(crate) fn hole_in_log_fails_open(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "hole");
    repo.create(record_for(id, "hole"), &document)
        .expect("create");
    for revision in 1..=4_u64 {
        append_rename(
            repo,
            id,
            &mut document,
            revision,
            actor(13),
            command(revision),
            "h",
        );
    }

    (hooks.punch_hole)(id, 2);

    match repo.open(id) {
        Err(StorageError::Corrupt { reason, .. }) => {
            assert!(
                reason.contains("hole"),
                "reason should name the hole: {reason}"
            );
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
}

pub(crate) fn snapshot_hash_mismatch_fails_open(repo: &dyn DiagramRepository, hooks: &SuiteHooks) {
    let id = next_diagram_id();
    let document = suite_diagram(id, "hash");
    repo.create(record_for(id, "hash"), &document)
        .expect("create");

    (hooks.corrupt_snapshot_hash)(id);

    match repo.open(id) {
        Err(StorageError::Corrupt { reason, .. }) => {
            assert!(
                reason.contains("hash"),
                "reason should name the hash: {reason}"
            );
        }
        other => panic!("expected Corrupt, got {other:?}"),
    }
    match repo.load_snapshot(id) {
        Err(StorageError::Corrupt { .. }) => {}
        other => panic!("load_snapshot must verify the hash: {other:?}"),
    }
}

/// The host-injected replay validator decides semantic re-validation: an
/// event that no longer applies fails the open (Spec §12).
pub(crate) fn replay_validator_failure(hooks: &SuiteHooks) {
    let repo = (hooks.fresh_with_rejecting_validator)();
    let id = next_diagram_id();
    let document = suite_diagram(id, "validator");
    repo.create(record_for(id, "validator"), &document)
        .expect("create");
    append_rename(
        repo.as_ref(),
        id,
        &mut document.clone(),
        1,
        actor(14),
        command(1),
        "v",
    );

    match repo.open(id) {
        Err(StorageError::Corrupt { reason, .. }) => {
            assert!(
                reason.to_lowercase().contains("replay"),
                "reason should name the replay failure: {reason}"
            );
        }
        other => panic!("expected the rejecting validator to fail the open: {other:?}"),
    }
}

pub(crate) fn view_state_crud(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let document = suite_diagram(id, "view");
    repo.create(record_for(id, "view"), &document)
        .expect("create");

    assert_eq!(repo.load_view_state(id).expect("load"), None);

    let view = PersonalView::default_view();
    repo.save_view_state(id, &view).expect("save");
    assert_eq!(repo.load_view_state(id).expect("load"), Some(view.clone()));

    // Upsert.
    let updated = PersonalView::default_view();
    repo.save_view_state(id, &updated).expect("upsert");
    assert_eq!(repo.load_view_state(id).expect("load"), Some(updated));

    repo.delete_view_state(id).expect("delete");
    assert_eq!(repo.load_view_state(id).expect("load"), None);
    // Deleting a missing view state is not an error.
    repo.delete_view_state(id).expect("delete again");

    // View state cannot attach to a diagram that does not exist.
    match repo.save_view_state(next_diagram_id(), &PersonalView::default_view()) {
        Err(StorageError::UnknownDiagram { .. }) => {}
        other => panic!("expected UnknownDiagram, got {other:?}"),
    }
}

pub(crate) fn forced_snapshot_checks_state(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "forced");
    repo.create(record_for(id, "forced"), &document)
        .expect("create");
    let before = document.clone();
    append_rename(repo, id, &mut document, 1, actor(15), command(1), "forced");

    // The wrong (stale) document is refused.
    match repo.snapshot_now(id, &before) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid for a stale document, got {other:?}"),
    }

    // The right document compacts and prunes.
    let snapshot = repo.snapshot_now(id, &document).expect("snapshot_now");
    assert_eq!(snapshot.revision, 1);
    let state = repo.snapshot_state(id).expect("state");
    assert_eq!(state.snapshot_revision, 1);
    assert_eq!(state.events_since_snapshot, 0);
    let opened = repo.open(id).expect("open");
    assert_eq!(opened.replayed_events, 0);
    assert_eq!(opened.document, document);
}

pub(crate) fn delete_cascades(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "gone");
    repo.create(record_for(id, "gone"), &document)
        .expect("create");
    append_rename(repo, id, &mut document, 1, actor(16), command(1), "d");
    repo.save_view_state(id, &PersonalView::default_view())
        .expect("view");

    assert!(repo.list().expect("list").iter().any(|s| s.id == id));
    repo.delete(id).expect("delete");
    assert!(!repo.list().expect("list").iter().any(|s| s.id == id));
    match repo.open(id) {
        Err(StorageError::UnknownDiagram { .. }) => {}
        other => panic!("expected UnknownDiagram after delete, got {other:?}"),
    }
    // Receipts cascaded too.
    assert_eq!(
        repo.receipt(ReceiptKey {
            diagram_id: id,
            actor_id: actor(16),
            command_id: command(1)
        })
        .expect("receipt after delete"),
        None
    );
}

pub(crate) fn create_rejects_duplicates_and_foreign_documents(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let document = suite_diagram(id, "twice");
    repo.create(record_for(id, "twice"), &document)
        .expect("create");
    match repo.create(record_for(id, "twice"), &document) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid on duplicate create, got {other:?}"),
    }
    // A document whose id disagrees with the record is refused.
    let foreign = suite_diagram(next_diagram_id(), "other");
    match repo.create(record_for(id, "mismatch"), &foreign) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid on id mismatch, got {other:?}"),
    }
}

pub(crate) fn list_is_sorted_by_recency(repo: &dyn DiagramRepository) {
    let a = next_diagram_id();
    let b = next_diagram_id();
    repo.create(record_for(a, "older"), &suite_diagram(a, "older"))
        .expect("create a");
    repo.create(record_for(b, "newer"), &suite_diagram(b, "newer"))
        .expect("create b");

    let summaries = repo.list().expect("list");
    assert!(summaries.len() >= 2);
    assert!(
        summaries.windows(2).all(|pair| {
            pair[0].updated_at_millis > pair[1].updated_at_millis
                || (pair[0].updated_at_millis == pair[1].updated_at_millis
                    && pair[0].id.as_uuid() < pair[1].id.as_uuid())
        }),
        "list must be newest-first with a stable id tie-break: {summaries:?}"
    );
}

/// The test-side reducer, wired where production wires the engine-backed
/// validator: applies rename events to the replayed state and rejects
/// events that no longer fit the document (the Spec §12 "replayed events
/// must re-validate or open fails" guarantee, end to end).
pub(crate) struct RenameApplier;

impl ReplayValidator for RenameApplier {
    fn validate_event(
        &self,
        state: &Diagram,
        event: &wire::CommittedBatch,
    ) -> Result<Diagram, StorageError> {
        let corrupt = |reason: String| StorageError::Corrupt {
            diagram: state.id,
            reason: format!("replay validation failed: {reason}"),
            backup: None,
        };
        let mut next = state.clone();
        for operation in &event.operations {
            match &operation.kind {
                Some(wire::operation::Kind::RenameEntity(rename)) => {
                    let entity_id = EntityId::from(
                        wire_uuid::uuid_from_bytes(&rename.entity_id, "entity_id")
                            .map_err(|e| corrupt(format!("bad entity id: {e}")))?,
                    );
                    match next.entities.get_mut(&entity_id) {
                        Some(entity) => entity.name = rename.name.clone(),
                        None => {
                            return Err(corrupt(
                                "rename targets an entity the document does not have".to_owned(),
                            ));
                        }
                    }
                }
                _ => return Err(corrupt("unsupported operation in replay".to_owned())),
            }
        }
        Ok(next)
    }
}

/// With the storage-only structural validator (no reducer wired), open
/// still replays contiguity and decode but the document stays at snapshot
/// state — the documented behavior hosts see before wiring the engine.
pub(crate) fn structural_replay_keeps_snapshot_state(hooks: &SuiteHooks) {
    let repo = (hooks.fresh_structural)();
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "structural");
    repo.create(record_for(id, "structural"), &document)
        .expect("create");
    for revision in 1..=3_u64 {
        append_rename(
            repo.as_ref(),
            id,
            &mut document,
            revision,
            actor(17),
            command(revision),
            &format!("s{revision}"),
        );
    }
    let opened = repo.open(id).expect("open");
    assert_eq!(opened.replayed_events, 3);
    assert_eq!(opened.record.head_revision, 3);
    assert_eq!(
        sqlly_diagram_model::canonical_hash(&opened.document),
        sqlly_diagram_model::canonical_hash(&suite_diagram(id, "structural")),
        "structural replay counts events but does not mutate the document"
    );
}

pub(crate) fn rename_updates_record_and_snapshot(repo: &dyn DiagramRepository) {
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "alpha");
    repo.create(record_for(id, "alpha"), &document)
        .expect("create");
    append_rename(
        repo,
        id,
        &mut document,
        1,
        actor(40),
        command(1),
        "users_v1",
    );
    append_rename(
        repo,
        id,
        &mut document,
        2,
        actor(40),
        command(2),
        "users_v2",
    );

    // Renaming to the current name is a no-op: no compaction, no backup.
    let unchanged = repo.rename(id, "alpha").expect("no-op rename");
    assert_eq!(unchanged.name, "alpha");
    assert_eq!(unchanged.head_revision, 2);
    assert_eq!(unchanged.snapshot_revision, 0);
    assert!(repo.backups().expect("backups").is_empty());

    // Renaming to a new name compacts at head, cuts a backup, and updates both
    // the library row and the canonical document.
    let renamed = repo.rename(id, "beta").expect("rename");
    assert_eq!(renamed.name, "beta");
    assert_eq!(renamed.head_revision, 2);
    assert_eq!(renamed.snapshot_revision, 2);
    assert_eq!(repo.backups().expect("backups").len(), 1);

    let opened = repo.open(id).expect("open after rename");
    assert_eq!(opened.record.name, "beta");
    assert_eq!(opened.document.name, "beta");
    assert_eq!(opened.replayed_events, 0);
    assert_eq!(
        opened
            .document
            .entities
            .values()
            .next()
            .expect("entity")
            .name,
        "users_v2"
    );

    // Invalid name (> 255 bytes) is rejected before writing.
    let too_long = "x".repeat(sqlly_diagram_model::validation::MAX_NAME_BYTES + 1);
    match repo.rename(id, &too_long) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid for overlong name, got {other:?}"),
    }
    assert_eq!(repo.record(id).expect("record").name, "beta");

    // Unknown diagram is reported.
    let missing = next_diagram_id();
    match repo.rename(missing, "gamma") {
        Err(StorageError::UnknownDiagram { diagram }) => assert_eq!(diagram, missing),
        other => panic!("expected UnknownDiagram, got {other:?}"),
    }
}

pub(crate) fn clone_diagram_copies_state_and_connections(repo: &dyn DiagramRepository) {
    let source_id = next_diagram_id();
    let mut document = suite_diagram(source_id, "origin");
    let src_key = SourceId::from(Uuid::from_u128(0x5001));
    document.sources.insert(
        src_key,
        SourceDescriptor {
            engine: "postgres".to_owned(),
            catalog: "app".to_owned(),
            connection_ref: None,
            snapshot_fingerprint: [0x11; 32],
            capabilities: SourceCapabilities::default(),
        },
    );
    repo.create(record_for(source_id, "origin"), &document)
        .expect("create source");
    append_rename(
        repo,
        source_id,
        &mut document,
        1,
        actor(41),
        command(1),
        "edited_entity",
    );

    // Save personal view (must NOT be copied) and connection mapping (MUST be copied).
    let view = PersonalView {
        show_minimap: true,
        ..PersonalView::default()
    };
    repo.save_view_state(source_id, &view).expect("save view");
    let mut mapping = SourceConnectionMapping::new();
    mapping.insert(src_key, "conn-prod");
    repo.save_source_connections(source_id, &mapping)
        .expect("save connections");

    // Same id as source is refused.
    match repo.clone_diagram_with_id(source_id, source_id, "self", false) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid for self-clone, got {other:?}"),
    }

    // Unknown source is refused.
    let missing = next_diagram_id();
    match repo.clone_diagram_with_id(missing, next_diagram_id(), "nope", false) {
        Err(StorageError::UnknownDiagram { diagram }) => assert_eq!(diagram, missing),
        other => panic!("expected UnknownDiagram, got {other:?}"),
    }

    // Clone without fresh_ids: preserves internal IDs and connection mapping.
    let verbatim_id = next_diagram_id();
    let verbatim_row = repo
        .clone_diagram_with_id(source_id, verbatim_id, "verbatim", false)
        .expect("clone verbatim");
    assert_eq!(verbatim_row.id, verbatim_id);
    assert_eq!(verbatim_row.name, "verbatim");
    assert_eq!(verbatim_row.head_revision, 0);
    assert_eq!(verbatim_row.snapshot_revision, 0);

    let opened_verbatim = repo.open(verbatim_id).expect("open verbatim");
    assert_eq!(opened_verbatim.document.id, verbatim_id);
    assert_eq!(opened_verbatim.document.name, "verbatim");
    assert_eq!(opened_verbatim.replayed_events, 0);
    assert_eq!(
        opened_verbatim
            .document
            .entities
            .values()
            .next()
            .expect("entity")
            .name,
        "edited_entity"
    );
    assert_eq!(
        opened_verbatim
            .document
            .sources
            .keys()
            .copied()
            .collect::<Vec<_>>(),
        vec![src_key]
    );
    assert_eq!(
        repo.load_view_state(verbatim_id).expect("load view"),
        None,
        "personal view state is not copied to a clone"
    );
    let verbatim_conns = repo
        .load_source_connections(verbatim_id)
        .expect("load connections")
        .expect("mapping copied");
    assert_eq!(verbatim_conns.get(src_key), Some("conn-prod"));

    // Clone with fresh_ids: re-derives internal IDs and remaps source connections.
    let fresh_id = next_diagram_id();
    let fresh_row = repo
        .clone_diagram_with_id(source_id, fresh_id, "fresh", true)
        .expect("clone fresh");
    assert_eq!(fresh_row.id, fresh_id);
    assert_eq!(fresh_row.name, "fresh");
    let opened_fresh = repo.open(fresh_id).expect("open fresh");
    let fresh_src_key = *opened_fresh
        .document
        .sources
        .keys()
        .next()
        .expect("remapped source");
    assert_ne!(
        fresh_src_key, src_key,
        "fresh_ids must re-derive source IDs"
    );
    assert_ne!(
        opened_fresh.document.entities.keys().next(),
        document.entities.keys().next(),
        "fresh_ids must re-derive entity IDs"
    );
    let fresh_conns = repo
        .load_source_connections(fresh_id)
        .expect("load fresh connections")
        .expect("remapped mapping");
    assert_eq!(fresh_conns.get(src_key), None);
    assert_eq!(fresh_conns.get(fresh_src_key), Some("conn-prod"));

    // Cloning onto an already-stored id is refused.
    match repo.clone_diagram_with_id(source_id, verbatim_id, "dup-id", false) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid for duplicate new_id, got {other:?}"),
    }

    // Cloning with an invalid name is refused.
    let too_long = "y".repeat(sqlly_diagram_model::validation::MAX_NAME_BYTES + 1);
    match repo.clone_diagram_with_id(source_id, next_diagram_id(), &too_long, false) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid for overlong clone name, got {other:?}"),
    }
}

pub(crate) fn source_connections_crud_and_cascade(repo: &dyn DiagramRepository) {
    let missing = next_diagram_id();
    match repo.load_source_connections(missing) {
        Err(StorageError::UnknownDiagram { diagram }) => assert_eq!(diagram, missing),
        other => panic!("expected UnknownDiagram on load, got {other:?}"),
    }
    match repo.save_source_connections(missing, &SourceConnectionMapping::new()) {
        Err(StorageError::UnknownDiagram { diagram }) => assert_eq!(diagram, missing),
        other => panic!("expected UnknownDiagram on empty save, got {other:?}"),
    }

    let id = next_diagram_id();
    let document = suite_diagram(id, "conns");
    repo.create(record_for(id, "conns"), &document)
        .expect("create");
    assert_eq!(
        repo.load_source_connections(id).expect("initial load"),
        None
    );

    let s1 = SourceId::from(Uuid::from_u128(0x6001));
    let s2 = SourceId::from(Uuid::from_u128(0x6002));

    // Empty connection reference is rejected before writing anything.
    let mut bad = SourceConnectionMapping::new();
    bad.insert(s1, "");
    match repo.save_source_connections(id, &bad) {
        Err(StorageError::Invalid(_)) => {}
        other => panic!("expected Invalid for empty connection_ref, got {other:?}"),
    }
    assert_eq!(repo.load_source_connections(id).expect("still empty"), None);

    // Save two entries, read back.
    let mut mapping = SourceConnectionMapping::new();
    mapping.insert(s1, "conn-a");
    mapping.insert(s2, "conn-b");
    repo.save_source_connections(id, &mapping)
        .expect("save two");
    let loaded = repo
        .load_source_connections(id)
        .expect("load two")
        .expect("present");
    assert_eq!(loaded, mapping);

    // Replace wholesale: omitted entry is removed.
    let mut replaced = SourceConnectionMapping::new();
    replaced.insert(s2, "conn-b-updated");
    repo.save_source_connections(id, &replaced)
        .expect("replace");
    let loaded = repo
        .load_source_connections(id)
        .expect("load replaced")
        .expect("present");
    assert_eq!(loaded.len(), 1);
    assert_eq!(loaded.get(s1), None);
    assert_eq!(loaded.get(s2), Some("conn-b-updated"));

    // Saving an empty mapping clears it to None.
    repo.save_source_connections(id, &SourceConnectionMapping::new())
        .expect("clear");
    assert_eq!(repo.load_source_connections(id).expect("cleared"), None);

    // Delete cascades source connections.
    repo.save_source_connections(id, &replaced)
        .expect("re-save before delete");
    repo.delete(id).expect("delete");
    match repo.load_source_connections(id) {
        Err(StorageError::UnknownDiagram { diagram }) => assert_eq!(diagram, id),
        other => panic!("expected UnknownDiagram after delete, got {other:?}"),
    }
}

pub(crate) fn concurrent_rename_detects_head_conflict(hooks: &SuiteHooks) {
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    struct InterleavingValidator {
        armed: AtomicBool,
        on_validate: Mutex<Option<Box<dyn FnOnce() + Send>>>,
    }

    impl ReplayValidator for InterleavingValidator {
        fn validate_event(
            &self,
            state: &Diagram,
            event: &wire::CommittedBatch,
        ) -> Result<Diagram, StorageError> {
            let mut next = state.clone();
            apply_rename(&mut next, event);
            if self.armed.swap(false, Ordering::SeqCst)
                && let Some(callback) = self.on_validate.lock().expect("callback lock").take()
            {
                callback();
            }
            Ok(next)
        }
    }

    let validator = Arc::new(InterleavingValidator {
        armed: AtomicBool::new(false),
        on_validate: Mutex::new(None),
    });
    let (first, second) =
        (hooks.fresh_with_validator)(Arc::clone(&validator) as Arc<dyn ReplayValidator>);
    let id = next_diagram_id();
    let mut document = suite_diagram(id, "race-rename");
    first
        .create(record_for(id, "race-rename"), &document)
        .expect("create");
    append_rename(
        first.as_ref(),
        id,
        &mut document,
        1,
        actor(42),
        command(1),
        "v1",
    );

    // Arm the validator so that while `first.rename` is replaying revision 1,
    // `second` advances the head to revision 2.
    let mut second_doc = document.clone();
    *validator.on_validate.lock().expect("callback lock") = Some(Box::new(move || {
        append_rename(
            second.as_ref(),
            id,
            &mut second_doc,
            2,
            actor(42),
            command(2),
            "v2",
        );
    }));
    validator.armed.store(true, Ordering::SeqCst);

    match first.rename(id, "renamed") {
        Err(StorageError::HeadConflict {
            expected: 1,
            actual: 2,
        }) => {}
        other => panic!("expected HeadConflict(1 -> 2), got {other:?}"),
    }
    let opened = first.open(id).expect("open after conflict");
    assert_eq!(opened.record.head_revision, 2);
    assert_eq!(opened.record.name, "race-rename");
}

/// The rejecting validator wired by `fresh_with_rejecting_validator`.
pub(crate) struct RejectEverything;

impl ReplayValidator for RejectEverything {
    fn validate_event(
        &self,
        _state: &Diagram,
        _event: &wire::CommittedBatch,
    ) -> Result<Diagram, StorageError> {
        Err(StorageError::Corrupt {
            diagram: DiagramId::from(Uuid::from_u128(0)),
            reason: "replay validation failed: event does not apply".to_owned(),
            backup: None,
        })
    }
}

/// `FixedClock` is the suite's default time source.
pub(crate) fn fixed_clock() -> Arc<FixedClock> {
    Arc::new(FixedClock::new(1_700_000_000_000))
}
