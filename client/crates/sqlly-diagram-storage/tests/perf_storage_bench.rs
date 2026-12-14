//! Deterministic, reproducible release benchmarks for `sqlly-diagram-storage`
//! (SQLite backend) on a 500-table canonical diagram (5,000 columns, 750 FKs,
//! 10 schemas, 10 areas, 20 notes).
//!
//! Run with:
//! `cargo test --release --all-features -p sqlly-diagram-storage --test perf_storage_bench -- --ignored --nocapture`

#![cfg(feature = "sqlite")]

use std::collections::BTreeMap;
use std::hint::black_box;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use sqlly_diagram_model::validation::{Severity, validate};
use sqlly_diagram_model::{
    ActorId, Area, AreaId, Cardinality, Column, ColumnId, CommandId, Constraint, ConstraintId,
    ConstraintKind, DefaultExpr, Diagram, DiagramId, Dialect, DisplayMode, EnforcementMeta, Entity,
    EntityId, EntityKind, FORMAT_VERSION, GenerationKind, Index, IndexId, IndexKey, LogicalPx,
    NameComparison, Note, NoteAnchor, NoteId, NoteStyle, Point, Provenance, Rect,
    ReferentialAction, Relationship, RelationshipId, RelationshipKind, Rgba8, Schema, SchemaId,
    Size, SortDirection, canonical_hash,
};
use sqlly_diagram_protocol::uuid as wire_uuid;
use sqlly_diagram_protocol::wire;
use sqlly_diagram_storage::{
    AcceptedEvent, AppendBatch, BackupPolicy, DiagramRecord, DiagramRepository, FixedClock,
    ReplayValidator, Result as StorageResult, SnapshotPolicy, SqliteRepository, StorageError,
    encoding,
};
use uuid::Uuid;

const NUM_SCHEMAS: usize = 10;
const TABLES_PER_SCHEMA: usize = 50;
const NUM_TABLES: usize = NUM_SCHEMAS * TABLES_PER_SCHEMA; // 500
const NUM_AREAS: usize = 10;
const NUM_NOTES: usize = 20;
const NUM_EVENTS: u64 = 50;

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// RAII temp directory cleaned up on drop (std only; crate has no `tempfile` dev-dep).
struct TempDir(PathBuf);

impl TempDir {
    fn new(label: &str) -> Self {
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

    fn db_path(&self) -> PathBuf {
        self.0.join("perf_500.db")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn det_uuid(tag: u32, a: u32, b: u32) -> Uuid {
    debug_assert!(tag != 0);
    let raw = ((tag as u128) << 96) | ((a as u128) << 48) | (b as u128);
    Uuid::from_u128(raw)
}

fn px(v: f64) -> LogicalPx {
    LogicalPx::from_f64(v).expect("valid logical px")
}

fn report_bench(name: &str, elapsed: Duration, extra: &str) {
    let ms = elapsed.as_secs_f64() * 1000.0;
    println!("BENCH|{name}|{ms:.3}|{extra}");
}

/// Applies `MoveEntities` operations onto `diagram.layout.positions` so replay
/// validation during `open` and `snapshot_now` reproduces the exact head state.
fn apply_move_entities(diagram: &mut Diagram, event: &wire::CommittedBatch) -> StorageResult<()> {
    for op in &event.operations {
        if let Some(wire::operation::Kind::MoveEntities(moved)) = &op.kind {
            for pos in &moved.positions {
                let entity_id = EntityId::from(
                    wire_uuid::uuid_from_bytes(&pos.entity_id, "entity_id").map_err(|e| {
                        StorageError::Corrupt {
                            diagram: diagram.id,
                            reason: format!("invalid entity_id in MoveEntities: {e}"),
                            backup: None,
                        }
                    })?,
                );
                let point = pos.position.ok_or_else(|| StorageError::Corrupt {
                    diagram: diagram.id,
                    reason: "missing position in MoveEntities".to_owned(),
                    backup: None,
                })?;
                diagram.layout.positions.insert(
                    entity_id,
                    Point::new(LogicalPx(point.x), LogicalPx(point.y)),
                );
            }
        }
    }
    Ok(())
}

struct MoveEntitiesValidator;

impl ReplayValidator for MoveEntitiesValidator {
    fn validate_event(
        &self,
        state: &Diagram,
        event: &wire::CommittedBatch,
    ) -> StorageResult<Diagram> {
        let mut next = state.clone();
        apply_move_entities(&mut next, event)?;
        Ok(next)
    }

    fn validate_event_in_place(
        &self,
        state: &mut Diagram,
        event: &wire::CommittedBatch,
    ) -> StorageResult<()> {
        apply_move_entities(state, event)
    }
}

/// Deterministic 500-table diagram (5,000 cols, 750 FKs, 10 schemas, 10 areas, 20 notes).
fn build_500_table_diagram() -> (Diagram, Vec<EntityId>) {
    let diagram_id = DiagramId::from(det_uuid(0x11, 0, 1));
    let mut diagram = Diagram::new(diagram_id, "perf_storage_500_tables", Dialect::Postgres);

    let mut schema_ids = Vec::with_capacity(NUM_SCHEMAS);
    for s in 0..NUM_SCHEMAS {
        let schema_id = SchemaId::from(det_uuid(0x21, s as u32, 0));
        diagram.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: format!("schema_{s:02}"),
                comment: Some(format!("Schema {s:02}")),
                comparison: NameComparison::from_dialect(Dialect::Postgres),
            },
        );
        schema_ids.push(schema_id);
    }

    let entity_ids: Vec<EntityId> = (0..NUM_TABLES)
        .map(|i| EntityId::from(det_uuid(0x31, i as u32, 0)))
        .collect();
    let id_col_ids: Vec<ColumnId> = (0..NUM_TABLES)
        .map(|i| ColumnId::from(det_uuid(0x41, i as u32, 0)))
        .collect();
    let parent_col_ids: Vec<ColumnId> = (0..NUM_TABLES)
        .map(|i| ColumnId::from(det_uuid(0x41, i as u32, 1)))
        .collect();
    let secondary_col_ids: Vec<ColumnId> = (0..NUM_TABLES)
        .map(|i| ColumnId::from(det_uuid(0x41, i as u32, 2)))
        .collect();

    let mut fk_counter: u32 = 0;

    for i in 0..NUM_TABLES {
        let schema_idx = i / TABLES_PER_SCHEMA;
        let schema_id = schema_ids[schema_idx];
        let entity_id = entity_ids[i];

        let col_ids: [ColumnId; 10] = [
            id_col_ids[i],
            parent_col_ids[i],
            secondary_col_ids[i],
            ColumnId::from(det_uuid(0x41, i as u32, 3)),
            ColumnId::from(det_uuid(0x41, i as u32, 4)),
            ColumnId::from(det_uuid(0x41, i as u32, 5)),
            ColumnId::from(det_uuid(0x41, i as u32, 6)),
            ColumnId::from(det_uuid(0x41, i as u32, 7)),
            ColumnId::from(det_uuid(0x41, i as u32, 8)),
            ColumnId::from(det_uuid(0x41, i as u32, 9)),
        ];

        let cols = [
            Column {
                id: col_ids[0],
                name: "id".to_owned(),
                ordinal: 0,
                normalized_type: "bigint".to_owned(),
                raw_type: "bigint".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: Some(GenerationKind::Identity),
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[1],
                name: "parent_id".to_owned(),
                ordinal: 1,
                normalized_type: "bigint".to_owned(),
                raw_type: "bigint".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: true,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[2],
                name: "secondary_id".to_owned(),
                ordinal: 2,
                normalized_type: "bigint".to_owned(),
                raw_type: "bigint".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: true,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[3],
                name: "code".to_owned(),
                ordinal: 3,
                normalized_type: "character varying".to_owned(),
                raw_type: "varchar(64)".to_owned(),
                length: Some(64),
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[4],
                name: "name".to_owned(),
                ordinal: 4,
                normalized_type: "character varying".to_owned(),
                raw_type: "varchar(200)".to_owned(),
                length: Some(200),
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[5],
                name: "amount".to_owned(),
                ordinal: 5,
                normalized_type: "numeric".to_owned(),
                raw_type: "numeric(12,2)".to_owned(),
                length: None,
                precision: Some(12),
                scale: Some(2),
                nullable: false,
                default: Some(DefaultExpr::Literal("0.00".to_owned())),
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[6],
                name: "status".to_owned(),
                ordinal: 6,
                normalized_type: "integer".to_owned(),
                raw_type: "integer".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: Some(DefaultExpr::Literal("0".to_owned())),
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[7],
                name: "is_active".to_owned(),
                ordinal: 7,
                normalized_type: "boolean".to_owned(),
                raw_type: "boolean".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: Some(DefaultExpr::Literal("true".to_owned())),
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[8],
                name: "created_at".to_owned(),
                ordinal: 8,
                normalized_type: "timestamp with time zone".to_owned(),
                raw_type: "timestamptz".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
            Column {
                id: col_ids[9],
                name: "notes".to_owned(),
                ordinal: 9,
                normalized_type: "text".to_owned(),
                raw_type: "text".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: true,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
        ];

        let mut column_data = BTreeMap::new();
        for col in cols {
            column_data.insert(col.id, col);
        }

        let enforcement = EnforcementMeta {
            enforced: true,
            validated: true,
        };
        let mut constraints = BTreeMap::new();
        let pk_id = ConstraintId::from(det_uuid(0x52, i as u32, 0));
        constraints.insert(
            pk_id,
            Constraint {
                id: pk_id,
                kind: ConstraintKind::PrimaryKey,
                columns: vec![col_ids[0]],
                name: Some(format!("pk_table_{i:03}")),
                expression: None,
                enforcement,
            },
        );

        if i >= 1 {
            let target_idx = i - 1;
            let fk_id = ConstraintId::from(det_uuid(0x53, i as u32, 0));
            let fk_name = format!("fk_table_{i:03}_parent");
            constraints.insert(
                fk_id,
                Constraint {
                    id: fk_id,
                    kind: ConstraintKind::ForeignKey {
                        ref_entity: entity_ids[target_idx],
                        ref_columns: vec![id_col_ids[target_idx]],
                        on_delete: Some(ReferentialAction::SetNull),
                        on_update: Some(ReferentialAction::NoAction),
                    },
                    columns: vec![col_ids[1]],
                    name: Some(fk_name.clone()),
                    expression: None,
                    enforcement,
                },
            );
            let rel_id = RelationshipId::from(det_uuid(0x61, fk_counter, 0));
            fk_counter += 1;
            diagram.relationships.insert(
                rel_id,
                Relationship {
                    id: rel_id,
                    source_entity: entity_id,
                    target_entity: entity_ids[target_idx],
                    column_pairs: vec![(col_ids[1], id_col_ids[target_idx])],
                    kind: RelationshipKind::ForeignKey,
                    cardinality: Cardinality::ManyToOne,
                    on_delete: Some(ReferentialAction::SetNull),
                    on_update: Some(ReferentialAction::NoAction),
                    provenance: Provenance::UserCreated,
                    constraint_name: Some(fk_name),
                },
            );
        }
        if (2..253).contains(&i) {
            let target_idx = i - 2;
            let fk_id = ConstraintId::from(det_uuid(0x53, i as u32, 1));
            let fk_name = format!("fk_table_{i:03}_secondary");
            constraints.insert(
                fk_id,
                Constraint {
                    id: fk_id,
                    kind: ConstraintKind::ForeignKey {
                        ref_entity: entity_ids[target_idx],
                        ref_columns: vec![id_col_ids[target_idx]],
                        on_delete: Some(ReferentialAction::Restrict),
                        on_update: Some(ReferentialAction::Cascade),
                    },
                    columns: vec![col_ids[2]],
                    name: Some(fk_name.clone()),
                    expression: None,
                    enforcement,
                },
            );
            let rel_id = RelationshipId::from(det_uuid(0x61, fk_counter, 1));
            fk_counter += 1;
            diagram.relationships.insert(
                rel_id,
                Relationship {
                    id: rel_id,
                    source_entity: entity_id,
                    target_entity: entity_ids[target_idx],
                    column_pairs: vec![(col_ids[2], id_col_ids[target_idx])],
                    kind: RelationshipKind::ForeignKey,
                    cardinality: Cardinality::ManyToOne,
                    on_delete: Some(ReferentialAction::Restrict),
                    on_update: Some(ReferentialAction::Cascade),
                    provenance: Provenance::UserCreated,
                    constraint_name: Some(fk_name),
                },
            );
        }

        let mut indexes = BTreeMap::new();
        let idx_id = IndexId::from(det_uuid(0x71, i as u32, 0));
        indexes.insert(
            idx_id,
            Index {
                id: idx_id,
                name: format!("idx_table_{i:03}_code_status"),
                method: Some("btree".to_owned()),
                keys: vec![
                    IndexKey {
                        column: Some(col_ids[3]),
                        direction: Some(SortDirection::Asc),
                        expression: None,
                    },
                    IndexKey {
                        column: Some(col_ids[6]),
                        direction: Some(SortDirection::Desc),
                        expression: None,
                    },
                ],
                includes: Vec::new(),
                predicate: None,
                unique: false,
                vendor_properties: BTreeMap::new(),
            },
        );

        diagram.entities.insert(
            entity_id,
            Entity {
                id: entity_id,
                schema: schema_id,
                kind: EntityKind::Table,
                name: format!("table_{i:03}"),
                columns: col_ids.to_vec(),
                column_data,
                constraints,
                indexes,
                comment: Some(format!("Table {i:03}")),
                definition: None,
                source_identity: None,
            },
        );

        let local_idx = i % TABLES_PER_SCHEMA;
        let col_slot = local_idx % 10;
        let row_slot = local_idx / 10;
        let band_y = (schema_idx as f64) * 2000.0;
        diagram.layout.positions.insert(
            entity_id,
            Point::new(
                px(80.0 + (col_slot as f64) * 320.0),
                px(80.0 + band_y + (row_slot as f64) * 360.0),
            ),
        );
        diagram
            .layout
            .sizes
            .insert(entity_id, Size::new(px(240.0), px(280.0)));
        diagram
            .layout
            .display_modes
            .insert(entity_id, DisplayMode::Expanded);
        diagram.layout.z_order.push(entity_id);
    }

    for a in 0..NUM_AREAS {
        let area_id = AreaId::from(det_uuid(0x81, a as u32, 0));
        let start = a * TABLES_PER_SCHEMA;
        let members = entity_ids[start..start + TABLES_PER_SCHEMA].to_vec();
        let band_y = (a as f64) * 2000.0;
        diagram.areas.insert(
            area_id,
            Area {
                id: area_id,
                parent: None,
                name: format!("area_{a:02}"),
                color: Rgba8::new(59, 130, 246, 40),
                members,
                rect: Rect::new(
                    Point::new(px(40.0), px(40.0 + band_y)),
                    Size::new(px(3280.0), px(1880.0)),
                ),
                collapsed: false,
            },
        );
    }

    for n in 0..NUM_NOTES {
        let note_id = NoteId::from(det_uuid(0x91, n as u32, 0));
        let anchor = if n < 10 {
            Some(NoteAnchor::Entity(entity_ids[n * 25]))
        } else if n < 15 {
            let t = n * 25 + 1;
            Some(NoteAnchor::Column(entity_ids[t], id_col_ids[t]))
        } else {
            None
        };
        diagram.notes.insert(
            note_id,
            Note {
                id: note_id,
                text: format!("Storage benchmark note #{n:02}"),
                anchor,
                style: NoteStyle {
                    color: Rgba8::new(254, 243, 199, 255),
                    font_size: px(13.0),
                },
                rect: Rect::new(
                    Point::new(px(3400.0), px(60.0 + (n as f64) * 140.0)),
                    Size::new(px(260.0), px(100.0)),
                ),
            },
        );
    }

    assert_eq!(diagram.schemas.len(), NUM_SCHEMAS);
    assert_eq!(diagram.entities.len(), NUM_TABLES);
    let total_cols: usize = diagram.entities.values().map(|e| e.columns.len()).sum();
    assert_eq!(total_cols, 5_000);
    assert_eq!(diagram.relationships.len(), 750);
    assert_eq!(diagram.areas.len(), NUM_AREAS);
    assert_eq!(diagram.notes.len(), NUM_NOTES);

    let errors: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "500-table storage benchmark diagram failed validation: {:?}",
        &errors[..errors.len().min(5)]
    );

    (diagram, entity_ids)
}

fn build_move_event(
    diagram_id: DiagramId,
    revision: u64,
    actor_id: ActorId,
    command_id: CommandId,
    entity_id: EntityId,
    new_pos: Point,
    state_hash: [u8; 32],
) -> AcceptedEvent {
    let operation = wire::Operation {
        kind: Some(wire::operation::Kind::MoveEntities(wire::MoveEntities {
            positions: vec![wire::EntityPosition {
                entity_id: wire_uuid::uuid_to_bytes(entity_id.as_uuid()),
                position: Some(wire::Point {
                    x: new_pos.x.0,
                    y: new_pos.y.0,
                }),
            }],
        })),
    };
    let event = wire::CommittedBatch {
        revision,
        command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
        actor_id: wire_uuid::uuid_to_bytes(actor_id.as_uuid()),
        operations: vec![operation.clone()],
        state_hash: wire_uuid::hash_to_bytes(&state_hash),
    };
    let request_hash = encoding::request_hash(&wire::CommandBatch {
        diagram_id: wire_uuid::uuid_to_bytes(diagram_id.as_uuid()),
        command_id: wire_uuid::uuid_to_bytes(command_id.as_uuid()),
        base_revision: revision - 1,
        operations: vec![operation],
        preconditions: Vec::new(),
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

#[test]
#[ignore = "release performance benchmark; run with --release --all-features -- --ignored --nocapture"]
fn perf_storage_bench_500() {
    let tmp = TempDir::new("perf-bench");
    let db_path = tmp.db_path();
    let clock = Arc::new(FixedClock::new(1_700_000_000_000));
    let no_auto_compact = SnapshotPolicy {
        max_events: 10_000,
        max_event_bytes: 256 * 1024 * 1024,
    };
    let backups = BackupPolicy { keep: 5 };
    let validator: Arc<dyn ReplayValidator> = Arc::new(MoveEntitiesValidator);

    let (initial_diagram, entity_ids) = build_500_table_diagram();
    let diagram_id = initial_diagram.id;

    let repo = SqliteRepository::open_with_config(
        &db_path,
        clock.clone(),
        no_auto_compact,
        backups,
        validator.clone(),
    )
    .expect("open sqlite repo");

    // 1. storage_sqlite_create_500
    let record = DiagramRecord {
        id: diagram_id,
        name: initial_diagram.name.clone(),
        dialect: initial_diagram.dialect,
        head_revision: 0,
        snapshot_revision: 0,
        format_version: FORMAT_VERSION,
        updated_at_millis: 0,
    };
    let t0 = Instant::now();
    let created = repo
        .create(black_box(record), black_box(&initial_diagram))
        .expect("create 500-table diagram");
    let elapsed = t0.elapsed();
    let created = black_box(created);
    assert_eq!(created.head_revision, 0);
    report_bench(
        "storage_sqlite_create_500",
        elapsed,
        &format!("entities={}", initial_diagram.entities.len()),
    );

    // Pre-build 50 sequential MoveEntities batches so the timed loop measures
    // `repo.append` rather than test fixture setup.
    let actor_id = ActorId::from(det_uuid(0xAA, 0, 1));
    let mut current_doc = initial_diagram.clone();
    let mut batches = Vec::with_capacity(NUM_EVENTS as usize);
    for rev in 1..=NUM_EVENTS {
        let entity_id = entity_ids[(rev as usize * 7) % NUM_TABLES];
        let prev_pos = current_doc.layout.positions[&entity_id];
        let new_pos = Point::new(
            LogicalPx(prev_pos.x.0 + 16 * LogicalPx::UNITS_PER_LOGICAL_PX),
            LogicalPx(prev_pos.y.0 + 8 * LogicalPx::UNITS_PER_LOGICAL_PX),
        );
        current_doc.layout.positions.insert(entity_id, new_pos);
        let state_hash = canonical_hash(&current_doc);
        let command_id = CommandId::from(det_uuid(0xCC, rev as u32, 0));
        let event = build_move_event(
            diagram_id, rev, actor_id, command_id, entity_id, new_pos, state_hash,
        );
        batches.push(AppendBatch {
            diagram_id,
            expected_head: rev - 1,
            entries: vec![event],
            post_state: current_doc.clone(),
        });
    }

    // 2. storage_sqlite_append_50_events_500
    let t0 = Instant::now();
    for batch in batches {
        clock.advance(10);
        let outcome = repo.append(black_box(batch)).expect("append MoveEntities");
        assert!(
            outcome.snapshot.is_none(),
            "SnapshotPolicy must prevent mid-loop compaction"
        );
        black_box(outcome);
    }
    let elapsed = t0.elapsed();
    let per_event_ms = (elapsed.as_secs_f64() * 1000.0) / (NUM_EVENTS as f64);
    report_bench(
        "storage_sqlite_append_50_events_500",
        elapsed,
        &format!("events={NUM_EVENTS} ms_per_event={per_event_ms:.3}"),
    );

    // Drop the handle so the next open is a true cold reopen from disk.
    drop(repo);

    // 3. storage_sqlite_open_replay_50_events_500
    let t0 = Instant::now();
    let cold_repo = SqliteRepository::open_with_config(
        &db_path,
        clock.clone(),
        no_auto_compact,
        backups,
        validator.clone(),
    )
    .expect("cold reopen sqlite repo");
    let opened = cold_repo
        .open(black_box(diagram_id))
        .expect("open + replay 50 events");
    let elapsed = t0.elapsed();
    let opened = black_box(opened);
    assert_eq!(opened.replayed_events, NUM_EVENTS);
    assert_eq!(opened.record.head_revision, NUM_EVENTS);
    assert_eq!(opened.record.snapshot_revision, 0);
    assert_eq!(
        canonical_hash(&opened.document),
        canonical_hash(&current_doc)
    );
    report_bench(
        "storage_sqlite_open_replay_50_events_500",
        elapsed,
        &format!(
            "replayed_events={} head_rev={}",
            opened.replayed_events, opened.record.head_revision
        ),
    );

    // 4. storage_sqlite_snapshot_now_500
    let t0 = Instant::now();
    let snap = cold_repo
        .snapshot_now(black_box(diagram_id), black_box(&current_doc))
        .expect("snapshot_now");
    let elapsed = t0.elapsed();
    let snap = black_box(snap);
    assert_eq!(snap.revision, NUM_EVENTS);
    report_bench(
        "storage_sqlite_snapshot_now_500",
        elapsed,
        &format!("revision={} blob_bytes={}", snap.revision, snap.blob_len),
    );

    // Drop again so the final open is a true cold reopen with 0 events to replay.
    drop(cold_repo);

    // 5. storage_sqlite_cold_reopen_500
    let t0 = Instant::now();
    let post_compact_repo =
        SqliteRepository::open_with_config(&db_path, clock, no_auto_compact, backups, validator)
            .expect("cold reopen after compaction");
    let reopened = post_compact_repo
        .open(black_box(diagram_id))
        .expect("open compacted diagram");
    let elapsed = t0.elapsed();
    let reopened = black_box(reopened);
    assert_eq!(reopened.replayed_events, 0);
    assert_eq!(reopened.record.snapshot_revision, NUM_EVENTS);
    assert_eq!(reopened.record.head_revision, NUM_EVENTS);
    assert_eq!(
        canonical_hash(&reopened.document),
        canonical_hash(&current_doc)
    );
    report_bench(
        "storage_sqlite_cold_reopen_500",
        elapsed,
        &format!(
            "replayed_events={} snapshot_rev={}",
            reopened.replayed_events, reopened.record.snapshot_revision
        ),
    );
}
