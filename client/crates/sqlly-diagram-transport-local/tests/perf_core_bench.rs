//! Deterministic release benchmarks for diagram model, protocol, engine, room,
//! and client session round-trips.
//!
//! Run with:
//! `cargo test --release -p sqlly-diagram-transport-local --test perf_core_bench -- --ignored --nocapture --test-threads=1`

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use prost::Message;
use sqlly_diagram_client::engine_api::{
    CommandBatch, DiagramReducer, EntityField, EntityPatch, EntityPosition, Operation, Reducer,
    command_batch_to_wire,
};
use sqlly_diagram_client::{DiagramSession, SessionConfig, SessionState};
use sqlly_diagram_model::{
    ActorId, Area, AreaId, Cardinality, Column, ColumnId, CommandId, Constraint, ConstraintId,
    ConstraintKind, Diagram, DiagramId, DiagramLayout, Dialect, Entity, EntityId, EntityKind,
    LogicalPx, NameComparison, Note, NoteId, Point, Provenance, Rect, Relationship, RelationshipId,
    RelationshipKind, Rgba8, Schema, SchemaId, SessionId, Severity, Size, canonical_hash, validate,
};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_room::{Room, RoomConfig, RoomOutput, SessionJoin};

const CARD_W: f64 = 220.0;
const CARD_H: f64 = 240.0;
const CELL_W: f64 = 320.0;
const CELL_H: f64 = 280.0;
const AREA_PAD: f64 = 24.0;
const AREA_GAP: f64 = 100.0;

#[derive(Clone, Copy)]
struct DiagramSpec {
    area_grid_cols: usize,
    area_grid_rows: usize,
    tables_per_area_cols: usize,
    tables_per_area_rows: usize,
}

impl DiagramSpec {
    const fn tables_20() -> Self {
        Self {
            area_grid_cols: 2,
            area_grid_rows: 1,
            tables_per_area_cols: 5,
            tables_per_area_rows: 2,
        }
    }

    const fn tables_500() -> Self {
        Self {
            area_grid_cols: 5,
            area_grid_rows: 2,
            tables_per_area_cols: 5,
            tables_per_area_rows: 10,
        }
    }

    const fn tables_2000() -> Self {
        Self {
            area_grid_cols: 5,
            area_grid_rows: 4,
            tables_per_area_cols: 10,
            tables_per_area_rows: 10,
        }
    }

    const fn area_count(self) -> usize {
        self.area_grid_cols * self.area_grid_rows
    }

    const fn tables_per_area(self) -> usize {
        self.tables_per_area_cols * self.tables_per_area_rows
    }

    const fn table_count(self) -> usize {
        self.area_count() * self.tables_per_area()
    }
}

struct ColDef {
    name: &'static str,
    norm_ty: &'static str,
    raw_ty: &'static str,
    nullable: bool,
    length: Option<u32>,
    precision: Option<u32>,
    scale: Option<i32>,
}

const COL_DEFS: [ColDef; 10] = [
    ColDef {
        name: "id",
        norm_ty: "bigint",
        raw_ty: "int8",
        nullable: false,
        length: None,
        precision: None,
        scale: None,
    },
    ColDef {
        name: "parent_id",
        norm_ty: "bigint",
        raw_ty: "int8",
        nullable: true,
        length: None,
        precision: None,
        scale: None,
    },
    ColDef {
        name: "ref_id",
        norm_ty: "bigint",
        raw_ty: "int8",
        nullable: true,
        length: None,
        precision: None,
        scale: None,
    },
    ColDef {
        name: "code",
        norm_ty: "varchar",
        raw_ty: "varchar(64)",
        nullable: false,
        length: Some(64),
        precision: None,
        scale: None,
    },
    ColDef {
        name: "name",
        norm_ty: "text",
        raw_ty: "text",
        nullable: false,
        length: None,
        precision: None,
        scale: None,
    },
    ColDef {
        name: "status",
        norm_ty: "varchar",
        raw_ty: "varchar(32)",
        nullable: false,
        length: Some(32),
        precision: None,
        scale: None,
    },
    ColDef {
        name: "amount",
        norm_ty: "numeric",
        raw_ty: "numeric(12,2)",
        nullable: true,
        length: None,
        precision: Some(12),
        scale: Some(2),
    },
    ColDef {
        name: "is_active",
        norm_ty: "boolean",
        raw_ty: "bool",
        nullable: false,
        length: None,
        precision: None,
        scale: None,
    },
    ColDef {
        name: "created_at",
        norm_ty: "timestamp",
        raw_ty: "timestamptz",
        nullable: false,
        length: None,
        precision: None,
        scale: None,
    },
    ColDef {
        name: "updated_at",
        norm_ty: "timestamp",
        raw_ty: "timestamptz",
        nullable: true,
        length: None,
        precision: None,
        scale: None,
    },
];

struct BenchFixture {
    diagram: Diagram,
    entity_ids: Vec<EntityId>,
}

fn px(v: f64) -> LogicalPx {
    LogicalPx::from_f64(v).expect("coordinate in range")
}

fn uid(tag: u128, index: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128((tag << 64) | (index + 1))
}

fn build_fixture(spec: DiagramSpec) -> BenchFixture {
    let table_count = spec.table_count();
    let area_count = spec.area_count();
    let schema_count = area_count;
    let diagram_id = DiagramId::new(uid(1, 0));
    let mut diagram = Diagram::new(diagram_id, "core-perf-bench", Dialect::Postgres);

    let schema_ids: Vec<SchemaId> = (0..schema_count)
        .map(|s| SchemaId::new(uid(2, s as u128)))
        .collect();
    for (s, &schema_id) in schema_ids.iter().enumerate() {
        diagram.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: format!("schema_{s:02}"),
                comment: None,
                comparison: NameComparison::from_dialect(Dialect::Postgres),
            },
        );
    }

    let entity_ids: Vec<EntityId> = (0..table_count)
        .map(|e| EntityId::new(uid(3, e as u128)))
        .collect();
    let col_id = |e: usize, c: usize| -> ColumnId { ColumnId::new(uid(4, (e * 16 + c) as u128)) };

    let area_w = spec.tables_per_area_cols as f64 * CELL_W - (CELL_W - CARD_W) + 2.0 * AREA_PAD;
    let area_h = spec.tables_per_area_rows as f64 * CELL_H - (CELL_H - CARD_H) + 2.0 * AREA_PAD;

    let mut positions = BTreeMap::new();
    let mut sizes = BTreeMap::new();
    let mut area_members: Vec<Vec<EntityId>> = vec![Vec::new(); area_count];

    for (e, &entity_id) in entity_ids.iter().enumerate() {
        let area_idx = e / spec.tables_per_area();
        let local_idx = e % spec.tables_per_area();
        let ac = area_idx % spec.area_grid_cols;
        let ar = area_idx / spec.area_grid_cols;
        let tc = local_idx % spec.tables_per_area_cols;
        let tr = local_idx / spec.tables_per_area_cols;

        let area_x = ac as f64 * (area_w + AREA_GAP);
        let area_y = ar as f64 * (area_h + AREA_GAP);
        let x = area_x + AREA_PAD + tc as f64 * CELL_W;
        let y = area_y + AREA_PAD + tr as f64 * CELL_H;

        positions.insert(entity_id, Point { x: px(x), y: px(y) });
        sizes.insert(
            entity_id,
            Size {
                w: px(CARD_W),
                h: px(CARD_H),
            },
        );
        area_members[area_idx].push(entity_id);

        let mut columns = Vec::with_capacity(COL_DEFS.len());
        let mut column_data = BTreeMap::new();
        for (c, def) in COL_DEFS.iter().enumerate() {
            let cid = col_id(e, c);
            columns.push(cid);
            column_data.insert(
                cid,
                Column {
                    id: cid,
                    name: def.name.to_owned(),
                    ordinal: c as u32,
                    normalized_type: def.norm_ty.to_owned(),
                    raw_type: def.raw_ty.to_owned(),
                    length: def.length,
                    precision: def.precision,
                    scale: def.scale,
                    nullable: def.nullable,
                    default: None,
                    generation: None,
                    collation: None,
                    comment: None,
                },
            );
        }

        let pk_id = ConstraintId::new(uid(5, e as u128));
        let mut constraints = BTreeMap::new();
        constraints.insert(
            pk_id,
            Constraint {
                id: pk_id,
                kind: ConstraintKind::PrimaryKey,
                columns: vec![col_id(e, 0)],
                name: Some(format!("t_{e:04}_pkey")),
                expression: None,
                enforcement: Default::default(),
            },
        );

        diagram.entities.insert(
            entity_id,
            Entity {
                id: entity_id,
                schema: schema_ids[area_idx],
                kind: EntityKind::Table,
                name: format!("table_{e:04}"),
                columns,
                column_data,
                constraints,
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );
    }

    let mut rel_idx: usize = 0;
    let stride = spec.tables_per_area_cols;
    for src_idx in 0..table_count {
        let targets: [Option<(usize, usize, &str)>; 2] = [
            Some(((src_idx + 1) % table_count, 1, "parent")),
            if src_idx.is_multiple_of(2) {
                Some(((src_idx + stride) % table_count, 2, "ref"))
            } else {
                None
            },
        ];

        for target in targets.into_iter().flatten() {
            let (tgt_idx, src_col_idx, suffix) = target;
            let src_entity = entity_ids[src_idx];
            let tgt_entity = entity_ids[tgt_idx];
            let src_col = col_id(src_idx, src_col_idx);
            let tgt_col = col_id(tgt_idx, 0);
            let fk_name = format!("fk_t{src_idx:04}_{suffix}");
            let fk_cid = ConstraintId::new(uid(6, rel_idx as u128));
            let rel_id = RelationshipId::new(uid(7, rel_idx as u128));

            if let Some(entity) = diagram.entities.get_mut(&src_entity) {
                entity.constraints.insert(
                    fk_cid,
                    Constraint {
                        id: fk_cid,
                        kind: ConstraintKind::ForeignKey {
                            ref_entity: tgt_entity,
                            ref_columns: vec![tgt_col],
                            on_delete: None,
                            on_update: None,
                        },
                        columns: vec![src_col],
                        name: Some(fk_name.clone()),
                        expression: None,
                        enforcement: Default::default(),
                    },
                );
            }

            diagram.relationships.insert(
                rel_id,
                Relationship {
                    id: rel_id,
                    source_entity: src_entity,
                    target_entity: tgt_entity,
                    column_pairs: vec![(src_col, tgt_col)],
                    kind: RelationshipKind::ForeignKey,
                    cardinality: Cardinality::OneToMany,
                    on_delete: None,
                    on_update: None,
                    provenance: Provenance::UserCreated,
                    constraint_name: Some(fk_name),
                },
            );
            rel_idx += 1;
        }
    }

    let area_palette = [
        Rgba8::new(59, 130, 246, 255),
        Rgba8::new(16, 185, 129, 255),
        Rgba8::new(245, 158, 11, 255),
        Rgba8::new(139, 92, 246, 255),
        Rgba8::new(236, 72, 153, 255),
    ];
    let mut note_idx: usize = 0;
    for (a, members) in area_members.into_iter().enumerate() {
        let ac = a % spec.area_grid_cols;
        let ar = a / spec.area_grid_cols;
        let area_x = ac as f64 * (area_w + AREA_GAP);
        let area_y = ar as f64 * (area_h + AREA_GAP);
        let area_id = AreaId::new(uid(8, a as u128));
        diagram.areas.insert(
            area_id,
            Area {
                id: area_id,
                parent: None,
                name: format!("Area {a:02}"),
                color: area_palette[a % area_palette.len()],
                members,
                rect: Rect {
                    origin: Point {
                        x: px(area_x),
                        y: px(area_y),
                    },
                    size: Size {
                        w: px(area_w),
                        h: px(area_h),
                    },
                },
                collapsed: false,
            },
        );

        for slot in 0..2 {
            let note_id = NoteId::new(uid(9, note_idx as u128));
            diagram.notes.insert(
                note_id,
                Note {
                    id: note_id,
                    text: format!("Domain note {note_idx:02} for area {a:02}"),
                    anchor: None,
                    style: Default::default(),
                    rect: Rect {
                        origin: Point {
                            x: px(area_x + 24.0 + slot as f64 * 220.0),
                            y: px(area_y + area_h + 16.0),
                        },
                        size: Size {
                            w: px(180.0),
                            h: px(48.0),
                        },
                    },
                },
            );
            note_idx += 1;
        }
    }

    diagram.layout = DiagramLayout {
        positions,
        sizes,
        display_modes: BTreeMap::new(),
        entity_colors: BTreeMap::new(),
        edge_waypoints: BTreeMap::new(),
        z_order: Vec::new(),
    };

    let errors: Vec<_> = validate(&diagram)
        .into_iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "benchmark fixture must validate cleanly, got: {errors:?}"
    );

    BenchFixture {
        diagram,
        entity_ids,
    }
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

fn median_ms(samples: &mut [Duration]) -> f64 {
    samples.sort_unstable();
    let mid = samples.len() / 2;
    if samples.len() % 2 == 1 {
        ms(samples[mid])
    } else {
        (ms(samples[mid - 1]) + ms(samples[mid])) / 2.0
    }
}

fn report(name: &str, value_ms: f64, extra: &str) {
    println!("BENCH|{name}|{value_ms:.3}|{extra}");
}

fn connect_session(diagram: Diagram) -> (Room, DiagramSession, SessionId, ActorId) {
    let diagram_id = diagram.id;
    let mut room = Room::with_engine(diagram, RoomConfig::default());
    let actor = ActorId::new(uid(0xA0, 0));
    let session_id = SessionId::new(uid(0xB0, 0));
    let mut session = DiagramSession::new(
        actor,
        "bench-user",
        Box::new(Reducer),
        SessionConfig::default(),
    );
    let request = session.connect_request(diagram_id);
    room.open_session(
        SessionJoin {
            session_id,
            actor,
            display_name: "bench-user".into(),
            role: wire::SessionRole::Editor,
            request,
        },
        0,
    )
    .expect("open_session");

    let outputs = room.take_outbox(session_id);
    let mut saw_snapshot = false;
    for output in outputs {
        match output {
            RoomOutput::OpenRoom(resp) => {
                session.open_room(resp).expect("session open_room");
            }
            RoomOutput::Snapshot(snap) => {
                session.apply_snapshot(&snap).expect("apply_snapshot");
                saw_snapshot = true;
            }
            RoomOutput::Envelope(env) => {
                session.handle_server_envelope(&env, 0);
            }
        }
    }
    if !saw_snapshot {
        let snap = room.snapshot();
        session.apply_snapshot(&snap).expect("apply_snapshot");
    }
    assert_eq!(session.state(), SessionState::Open);
    (room, session, session_id, actor)
}

fn run_canonical_hash(name: &str, spec: DiagramSpec, iterations: usize) {
    let fixture = build_fixture(spec);
    black_box(canonical_hash(&fixture.diagram));

    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        let digest = canonical_hash(&fixture.diagram);
        let elapsed = start.elapsed();
        black_box(digest);
        samples.push(elapsed);
    }
    report(
        name,
        median_ms(&mut samples),
        &format!("median_of={iterations} tables={}", fixture.entity_ids.len()),
    );
}

#[test]
#[ignore]
fn bench_model_canonical_hash_500() {
    run_canonical_hash("model_canonical_hash_500", DiagramSpec::tables_500(), 5);
}

#[test]
#[ignore]
fn bench_model_canonical_hash_2000() {
    run_canonical_hash("model_canonical_hash_2000", DiagramSpec::tables_2000(), 3);
}

fn run_validate(name: &str, spec: DiagramSpec, iterations: usize) {
    let fixture = build_fixture(spec);
    black_box(validate(&fixture.diagram));

    let mut samples = Vec::with_capacity(iterations);
    let mut diag_count = 0usize;
    for _ in 0..iterations {
        let start = Instant::now();
        let diags = validate(&fixture.diagram);
        let elapsed = start.elapsed();
        diag_count = diags.len();
        black_box(diags);
        samples.push(elapsed);
    }
    report(
        name,
        median_ms(&mut samples),
        &format!(
            "median_of={iterations} tables={} diagnostics={diag_count}",
            fixture.entity_ids.len()
        ),
    );
}

#[test]
#[ignore]
fn bench_model_validate_500() {
    run_validate("model_validate_500", DiagramSpec::tables_500(), 10);
}

#[test]
#[ignore]
fn bench_model_validate_2000() {
    run_validate("model_validate_2000", DiagramSpec::tables_2000(), 5);
}

#[test]
#[ignore]
fn bench_model_with_fresh_identity_500() {
    let fixture = build_fixture(DiagramSpec::tables_500());
    let ns = uid(0xC0, 0);
    black_box(
        fixture
            .diagram
            .with_fresh_identity(DiagramId::new(uid(0xC1, 0)), ns),
    );

    let iterations = 5;
    let mut samples = Vec::with_capacity(iterations);
    for i in 1..=iterations {
        let new_id = DiagramId::new(uid(0xC1, i as u128));
        let iter_ns = uid(0xC2, i as u128);
        let start = Instant::now();
        let cloned = fixture.diagram.with_fresh_identity(new_id, iter_ns);
        let elapsed = start.elapsed();
        black_box(cloned);
        samples.push(elapsed);
    }
    report(
        "model_with_fresh_identity_500",
        median_ms(&mut samples),
        &format!("median_of={iterations} tables=500"),
    );
}

fn run_protocol_encode_decode(
    encode_name: &str,
    decode_name: &str,
    spec: DiagramSpec,
    iterations: usize,
) {
    let fixture = build_fixture(spec);

    // Warmup encode
    let encoded_bytes = wire::Document::try_from(&fixture.diagram)
        .expect("to wire")
        .encode_to_vec();
    black_box(&encoded_bytes);

    let mut enc_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        let doc = wire::Document::try_from(&fixture.diagram).expect("to wire");
        let bytes = doc.encode_to_vec();
        let elapsed = start.elapsed();
        black_box(bytes);
        enc_samples.push(elapsed);
    }
    report(
        encode_name,
        median_ms(&mut enc_samples),
        &format!("median_of={iterations} bytes={}", encoded_bytes.len()),
    );

    // Warmup decode
    {
        let doc = wire::Document::decode(encoded_bytes.as_slice()).expect("prost decode");
        let model_doc = Diagram::try_from(doc).expect("from wire");
        black_box(model_doc);
    }

    let mut dec_samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let start = Instant::now();
        let doc = wire::Document::decode(encoded_bytes.as_slice()).expect("prost decode");
        let model_doc = Diagram::try_from(doc).expect("from wire");
        let elapsed = start.elapsed();
        black_box(model_doc);
        dec_samples.push(elapsed);
    }
    report(
        decode_name,
        median_ms(&mut dec_samples),
        &format!("median_of={iterations} bytes={}", encoded_bytes.len()),
    );
}

#[test]
#[ignore]
fn bench_protocol_doc_500() {
    run_protocol_encode_decode(
        "protocol_encode_doc_500",
        "protocol_decode_doc_500",
        DiagramSpec::tables_500(),
        5,
    );
}

#[test]
#[ignore]
fn bench_protocol_doc_2000() {
    run_protocol_encode_decode(
        "protocol_encode_doc_2000",
        "protocol_decode_doc_2000",
        DiagramSpec::tables_2000(),
        3,
    );
}

fn run_reducer_move_1(name: &str, spec: DiagramSpec, iterations: usize) {
    let fixture = build_fixture(spec);
    let target = fixture.entity_ids[0];
    let actor = ActorId::new(uid(0xD0, 0));
    let reducer = Reducer;

    let make_batch = |step: usize| CommandBatch {
        diagram_id: fixture.diagram.id,
        command_id: CommandId::new(uid(0xD1, step as u128)),
        actor,
        base_revision: 0,
        operations: vec![Operation::MoveEntities(vec![EntityPosition {
            entity: target,
            position: Point {
                x: px(100.0 + step as f64 * 8.0),
                y: px(100.0 + step as f64 * 4.0),
            },
        }])],
        preconditions: Vec::new(),
    };

    // Warmup
    black_box(
        reducer
            .apply(&fixture.diagram, &make_batch(0))
            .expect("warmup apply"),
    );

    let mut samples = Vec::with_capacity(iterations);
    for step in 1..=iterations {
        let batch = make_batch(step);
        let start = Instant::now();
        let applied = reducer.apply(&fixture.diagram, &batch).expect("apply move");
        let elapsed = start.elapsed();
        black_box(applied);
        samples.push(elapsed);
    }
    report(
        name,
        median_ms(&mut samples),
        &format!("median_of={iterations} tables={}", fixture.entity_ids.len()),
    );
}

#[test]
#[ignore]
fn bench_engine_reducer_move_1_500() {
    run_reducer_move_1("engine_reducer_move_1_500", DiagramSpec::tables_500(), 10);
}

#[test]
#[ignore]
fn bench_engine_reducer_move_1_2000() {
    run_reducer_move_1("engine_reducer_move_1_2000", DiagramSpec::tables_2000(), 5);
}

#[test]
#[ignore]
fn bench_engine_reducer_update_entity_500() {
    let fixture = build_fixture(DiagramSpec::tables_500());
    let target = fixture.entity_ids[0];
    let actor = ActorId::new(uid(0xD2, 0));
    let reducer = Reducer;

    let make_batch = |step: usize| CommandBatch {
        diagram_id: fixture.diagram.id,
        command_id: CommandId::new(uid(0xD3, step as u128)),
        actor,
        base_revision: 0,
        operations: vec![Operation::UpdateEntity {
            id: target,
            patch: EntityPatch {
                set_fields: vec![EntityField::Comment],
                comment: Some(format!("Benchmark entity comment revision {step}")),
                ..EntityPatch::default()
            },
        }],
        preconditions: Vec::new(),
    };

    // Warmup
    black_box(
        reducer
            .apply(&fixture.diagram, &make_batch(0))
            .expect("warmup update"),
    );

    let iterations = 10;
    let mut samples = Vec::with_capacity(iterations);
    for step in 1..=iterations {
        let batch = make_batch(step);
        let start = Instant::now();
        let applied = reducer
            .apply(&fixture.diagram, &batch)
            .expect("apply update");
        let elapsed = start.elapsed();
        black_box(applied);
        samples.push(elapsed);
    }
    report(
        "engine_reducer_update_entity_500",
        median_ms(&mut samples),
        &format!("median_of={iterations} tables=500"),
    );
}

fn run_e2e_session_room_move(name: &str, spec: DiagramSpec, warmup_moves: usize, moves: usize) {
    let fixture = build_fixture(spec);
    let target = fixture.entity_ids[0];
    let (mut room, mut session, session_id, _actor) = connect_session(fixture.diagram);

    let mut step_id: u128 = 0;
    let mut now_ms: u64 = 100;

    let mut do_move = |room: &mut Room, session: &mut DiagramSession| {
        step_id += 1;
        now_ms += 16;
        let cmd_id = CommandId::new(uid(0xE0, step_id));
        let ops = vec![Operation::MoveEntities(vec![EntityPosition {
            entity: target,
            position: Point {
                x: px(120.0 + step_id as f64 * 4.0),
                y: px(120.0 + step_id as f64 * 2.0),
            },
        }])];
        session
            .submit_with_id(cmd_id, ops, Vec::new(), now_ms)
            .expect("submit_with_id");
        for env in session.take_outgoing() {
            room.handle_envelope(session_id, &env, now_ms)
                .expect("room handle_envelope");
        }
        for output in room.take_outbox(session_id) {
            if let RoomOutput::Envelope(srv_env) = output {
                black_box(session.handle_server_envelope(&srv_env, now_ms));
            }
        }
    };

    for _ in 0..warmup_moves {
        do_move(&mut room, &mut session);
    }
    let rev_before = room.revision();
    assert_eq!(session.confirmed_revision(), rev_before);

    let start = Instant::now();
    for _ in 0..moves {
        do_move(&mut room, &mut session);
    }
    let total = start.elapsed();
    assert_eq!(room.revision(), rev_before + moves as u64);
    assert_eq!(session.confirmed_revision(), room.revision());

    let mean_ms = ms(total) / moves as f64;
    report(
        name,
        mean_ms,
        &format!(
            "ms_per_move moves={moves} total_ms={:.3} tables={}",
            ms(total),
            fixture.entity_ids.len()
        ),
    );
}

#[test]
#[ignore]
fn bench_e2e_session_room_move_500() {
    run_e2e_session_room_move(
        "e2e_session_room_move_500",
        DiagramSpec::tables_500(),
        2,
        20,
    );
}

#[test]
#[ignore]
fn bench_e2e_session_room_move_2000() {
    run_e2e_session_room_move(
        "e2e_session_room_move_2000",
        DiagramSpec::tables_2000(),
        1,
        5,
    );
}

#[test]
#[ignore]
fn bench_room_snapshot_10_joins_500() {
    let fixture = build_fixture(DiagramSpec::tables_500());
    let room = Room::with_engine(fixture.diagram, RoomConfig::default());

    // Warmup
    let warmup = room.snapshot();
    let bytes = match &warmup.payload {
        Some(wire::snapshot_response::Payload::Document(b)) => b.len(),
        _ => 0,
    };
    black_box(warmup);

    let joins = 10;
    let start = Instant::now();
    for _ in 0..joins {
        let snap = room.snapshot();
        black_box(snap);
    }
    let total = start.elapsed();
    let total_ms = ms(total);
    report(
        "room_snapshot_10_joins_500",
        total_ms,
        &format!(
            "joins={joins} ms_per_snapshot={:.3} bytes={bytes}",
            total_ms / joins as f64
        ),
    );
}

#[test]
#[ignore]
fn bench_room_dedupe_5000_commits() {
    let fixture = build_fixture(DiagramSpec::tables_20());
    let diagram_id = fixture.diagram.id;
    let target = fixture.entity_ids[0];
    let config = RoomConfig::default();
    let dedupe_cap = config.dedupe_capacity;
    assert_eq!(dedupe_cap, 4096, "expect default dedupe_capacity == 4096");

    let mut room = Room::with_engine(fixture.diagram, config);
    let actor = ActorId::new(uid(0xF0, 0));
    let session_id = SessionId::new(uid(0xF1, 0));
    let mut session = DiagramSession::new(
        actor,
        "dedupe-bench",
        Box::new(Reducer),
        SessionConfig::default(),
    );
    let request = session.connect_request(diagram_id);
    room.open_session(
        SessionJoin {
            session_id,
            actor,
            display_name: "dedupe-bench".into(),
            role: wire::SessionRole::Editor,
            request,
        },
        0,
    )
    .expect("open_session");
    black_box(room.take_outbox(session_id));

    let total_commits: usize = 5000;
    let start = Instant::now();
    let mut split_4096 = Duration::ZERO;

    for i in 0..total_commits {
        let rev = room.revision();
        let batch = CommandBatch {
            diagram_id,
            command_id: CommandId::new(uid(0xF2, i as u128)),
            actor,
            base_revision: rev,
            operations: vec![Operation::MoveEntities(vec![EntityPosition {
                entity: target,
                position: Point {
                    x: px(40.0 + (i % 256) as f64 * 2.0),
                    y: px(40.0 + (i / 256) as f64 * 2.0),
                },
            }])],
            preconditions: Vec::new(),
        };
        let wire_batch = command_batch_to_wire(&batch).expect("batch to wire");
        let envelope = wire::ClientEnvelope {
            body: Some(wire::client_envelope::Body::Command(wire_batch)),
        };
        let now_ms = (i as u64 + 1) * 10;
        room.handle_envelope(session_id, &envelope, now_ms)
            .expect("commit");
        black_box(room.take_outbox(session_id));

        if i + 1 == dedupe_cap {
            split_4096 = start.elapsed();
        }
    }
    let total = start.elapsed();
    assert_eq!(room.revision(), total_commits as u64);

    let total_ms = ms(total);
    let fill_ms = ms(split_4096);
    let steady_ms = total_ms - fill_ms;
    let steady_commits = total_commits - dedupe_cap;
    report(
        "room_dedupe_5000_commits",
        total_ms,
        &format!(
            "commits={total_commits} us_per_commit={:.2} fill_4096_ms={fill_ms:.3} steady_{steady_commits}_ms={steady_ms:.3}",
            (total_ms * 1_000.0) / total_commits as f64
        ),
    );
}
