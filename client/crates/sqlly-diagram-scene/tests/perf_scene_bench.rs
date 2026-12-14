//! Deterministic release benchmarks for `sqlly-diagram-scene`.
//!
//! Run with:
//! `cargo test --release -p sqlly-diagram-scene --test perf_scene_bench -- --ignored --nocapture --test-threads=1`

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use sqlly_diagram_geometry::{Camera, Fixed, Point, Rect, ScreenPos, Size};
use sqlly_diagram_model::{
    Area, AreaId, Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, Diagram,
    DiagramId, DiagramLayout, Dialect, Entity, EntityId, EntityKind, LogicalPx, NameComparison,
    Note, NoteId, Point as ModelPoint, Provenance, Rect as ModelRect, Relationship, RelationshipId,
    RelationshipKind, Rgba8, Schema, SchemaId, Severity, Size as ModelSize, ViewFilters, validate,
};
use sqlly_diagram_scene::{
    CanvasAction, CanvasModifiers, DragPreview, DragState, PointerButton, SceneCache,
    SceneController, SceneOptions, SceneView, VisibilityOptions, build_primitives,
    build_scene_with_options, model_point,
};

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
    include_sizes: bool,
}

impl DiagramSpec {
    const fn tables_500(include_sizes: bool) -> Self {
        Self {
            area_grid_cols: 5,
            area_grid_rows: 2,
            tables_per_area_cols: 5,
            tables_per_area_rows: 10,
            include_sizes,
        }
    }

    const fn tables_2000(include_sizes: bool) -> Self {
        Self {
            area_grid_cols: 5,
            area_grid_rows: 4,
            tables_per_area_cols: 10,
            tables_per_area_rows: 10,
            include_sizes,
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

fn fx(v: f64) -> Fixed {
    Fixed::from_f64(v).expect("fixed in range")
}

fn uid(tag: u128, index: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128((tag << 64) | (index + 1))
}

fn build_fixture(spec: DiagramSpec) -> BenchFixture {
    let table_count = spec.table_count();
    let area_count = spec.area_count();
    let schema_count = area_count;
    let diagram_id = DiagramId::new(uid(1, 0));
    let mut diagram = Diagram::new(diagram_id, "scene-perf-bench", Dialect::Postgres);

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

        positions.insert(entity_id, ModelPoint { x: px(x), y: px(y) });
        if spec.include_sizes {
            sizes.insert(
                entity_id,
                ModelSize {
                    w: px(CARD_W),
                    h: px(CARD_H),
                },
            );
        }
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

    // Build 1.5 FKs per table (750 for 500 tables; 3,000 for 2,000 tables).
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

    // Build areas (10 for 500 tables; 20 for 2,000 tables) and 2 notes per area.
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
                rect: ModelRect {
                    origin: ModelPoint {
                        x: px(area_x),
                        y: px(area_y),
                    },
                    size: ModelSize {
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
                    rect: ModelRect {
                        origin: ModelPoint {
                            x: px(area_x + 24.0 + slot as f64 * 220.0),
                            y: px(area_y + area_h + 16.0),
                        },
                        size: ModelSize {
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

fn viewport_1280x800() -> Size {
    Size::new(fx(1280.0), fx(800.0))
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

fn build_controller_frame(
    controller: &mut SceneController,
    diagram: &Diagram,
    filters: &ViewFilters,
) -> sqlly_diagram_scene::DrawList {
    let view = SceneView {
        selection: &controller.selection,
        selected_relationships: &controller.selected_relationships,
        hover: controller.hover,
        drag_positions: &controller.drag_positions,
        marquee: controller.marquee,
        connect: controller.connect,
        connect_target: None,
        cursors: Vec::new(),
        filters,
    };
    let options = SceneOptions {
        visibility: &controller.visibility,
        selected_areas: &controller.selected_areas,
        selected_notes: &controller.selected_notes,
        preview: &controller.preview,
        handles: &controller.handles,
        snap_guides: &controller.snap_guides,
        ..SceneOptions::default()
    };
    build_scene_with_options(
        diagram,
        &controller.camera,
        controller.viewport,
        view,
        &options,
        &mut controller.cache,
    )
}

fn run_cold_rebuild(name: &str, spec: DiagramSpec, iterations: usize) {
    let fixture = build_fixture(spec);
    assert!(fixture.diagram.layout.sizes.is_empty());
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();
    let viewport = viewport_1280x800();
    let camera = Camera::new(Point::new(fx(0.0), fx(0.0)), 0.85);
    let empty_drag = BTreeMap::new();
    let options = SceneOptions::default();

    // Warmup
    {
        let mut cache = SceneCache::new();
        cache.sync_scene(&fixture.diagram, &filters, &vis, &preview);
        let view = SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &empty_drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        let list = build_scene_with_options(
            &fixture.diagram,
            &camera,
            viewport,
            view,
            &options,
            &mut cache,
        );
        black_box(list.cards.len());
    }

    let mut samples = Vec::with_capacity(iterations);
    let mut last_cards = 0;
    let mut last_edges = 0;
    for _ in 0..iterations {
        let start = Instant::now();
        let mut cache = SceneCache::new();
        cache.sync_scene(&fixture.diagram, &filters, &vis, &preview);
        let view = SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &empty_drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        let list = build_scene_with_options(
            &fixture.diagram,
            &camera,
            viewport,
            view,
            &options,
            &mut cache,
        );
        let elapsed = start.elapsed();
        last_cards = list.cards.len();
        last_edges = list.edges.len();
        black_box(list);
        samples.push(elapsed);
    }

    let med = median_ms(&mut samples);
    report(
        name,
        med,
        &format!(
            "median_of={iterations} tables={} drawn_cards={last_cards} drawn_edges={last_edges}",
            fixture.entity_ids.len()
        ),
    );
}

#[test]
#[ignore]
fn bench_scene_cold_rebuild_500() {
    run_cold_rebuild("scene_cold_rebuild_500", DiagramSpec::tables_500(false), 5);
}

#[test]
#[ignore]
fn bench_scene_cold_rebuild_2000() {
    run_cold_rebuild(
        "scene_cold_rebuild_2000",
        DiagramSpec::tables_2000(false),
        3,
    );
}

fn run_pan_zoomed_in(name: &str, spec: DiagramSpec, frames: usize) {
    let fixture = build_fixture(spec);
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();
    let viewport = viewport_1280x800();
    let empty_drag = BTreeMap::new();
    let options = SceneOptions::default();

    let mut cache = SceneCache::new();
    cache.sync_scene(&fixture.diagram, &filters, &vis, &preview);

    let zoom = 1.0;
    let base_x = 120.0;
    let base_y = 120.0;

    // Warmup frame
    {
        let camera = Camera::new(Point::new(fx(base_x), fx(base_y)), zoom);
        let view = SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &empty_drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        black_box(build_scene_with_options(
            &fixture.diagram,
            &camera,
            viewport,
            view,
            &options,
            &mut cache,
        ));
    }

    let mut total_cards = 0usize;
    let start = Instant::now();
    for frame in 0..frames {
        let pan = Point::new(
            fx(base_x + frame as f64 * 24.0),
            fx(base_y + frame as f64 * 14.0),
        );
        let camera = Camera::new(pan, zoom);
        let view = SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &empty_drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        let list = build_scene_with_options(
            &fixture.diagram,
            &camera,
            viewport,
            view,
            &options,
            &mut cache,
        );
        total_cards += list.cards.len();
        black_box(list);
    }
    let total = start.elapsed();
    let mean_ms = ms(total) / frames as f64;
    let avg_cards = total_cards as f64 / frames as f64;
    report(
        name,
        mean_ms,
        &format!(
            "ms_per_frame frames={frames} total_ms={:.3} avg_cards={avg_cards:.1}",
            ms(total)
        ),
    );
}

#[test]
#[ignore]
fn bench_scene_pan_zoomed_in_500() {
    run_pan_zoomed_in("scene_pan_zoomed_in_500", DiagramSpec::tables_500(true), 50);
}

#[test]
#[ignore]
fn bench_scene_pan_zoomed_in_2000() {
    run_pan_zoomed_in(
        "scene_pan_zoomed_in_2000",
        DiagramSpec::tables_2000(true),
        20,
    );
}

#[test]
#[ignore]
fn bench_scene_overview_500() {
    let fixture = build_fixture(DiagramSpec::tables_500(true));
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();
    let viewport = viewport_1280x800();
    let empty_drag = BTreeMap::new();
    let options = SceneOptions::default();

    let mut cache = SceneCache::new();
    cache.sync_scene(&fixture.diagram, &filters, &vis, &preview);
    let bounds = cache.content_bounds().expect("non-empty diagram");
    let camera = Camera::default().fit(bounds, viewport, fx(24.0));

    // Warmup
    {
        let view = SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &empty_drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        let list = build_scene_with_options(
            &fixture.diagram,
            &camera,
            viewport,
            view,
            &options,
            &mut cache,
        );
        assert_eq!(list.cards.len(), 500);
        black_box(list);
    }

    let frames = 10;
    let mut last_edges = 0;
    let start = Instant::now();
    for _ in 0..frames {
        let view = SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &empty_drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        let list = build_scene_with_options(
            &fixture.diagram,
            &camera,
            viewport,
            view,
            &options,
            &mut cache,
        );
        last_edges = list.edges.len();
        black_box(list);
    }
    let total = start.elapsed();
    let mean_ms = ms(total) / frames as f64;
    report(
        "scene_overview_500",
        mean_ms,
        &format!(
            "ms_per_frame frames={frames} total_ms={:.3} zoom={:.4} cards=500 edges={last_edges}",
            ms(total),
            camera.zoom
        ),
    );
}

fn run_drag_1card(name: &str, spec: DiagramSpec, frames: usize) {
    let fixture = build_fixture(spec);
    let filters = ViewFilters::default();
    let viewport = viewport_1280x800();

    let target_entity = fixture.entity_ids[spec.tables_per_area_cols + 2];
    let mut controller = SceneController::new();
    controller.viewport = viewport;
    controller.snap.enabled = false;
    controller.sync(&fixture.diagram, &filters);

    let card_rect = controller
        .cache
        .card_rect(target_entity)
        .expect("target card rect");
    let center = card_rect.center();
    controller.camera = Camera::new(Point::new(center.x - fx(480.0), center.y - fx(300.0)), 0.85);

    let start_screen = controller.camera.world_to_screen(center);
    controller.press(
        start_screen,
        PointerButton::Primary,
        CanvasModifiers::default(),
        &fixture.diagram,
    );
    assert!(
        matches!(controller.drag, DragState::Move { .. }),
        "expected Move drag on target card"
    );

    // Warmup
    for i in 1..=2 {
        let screen = ScreenPos::new(
            start_screen.x + i as f64 * 3.0,
            start_screen.y + i as f64 * 2.0,
        );
        controller.move_pointer(screen, &fixture.diagram, &filters);
        black_box(build_controller_frame(
            &mut controller,
            &fixture.diagram,
            &filters,
        ));
    }

    let start = Instant::now();
    for frame in 0..frames {
        let screen = ScreenPos::new(
            start_screen.x + 10.0 + frame as f64 * 4.0,
            start_screen.y + 6.0 + frame as f64 * 2.5,
        );
        controller.move_pointer(screen, &fixture.diagram, &filters);
        let list = build_controller_frame(&mut controller, &fixture.diagram, &filters);
        black_box(list);
    }
    let total = start.elapsed();
    let mean_ms = ms(total) / frames as f64;
    report(
        name,
        mean_ms,
        &format!("ms_per_frame frames={frames} total_ms={:.3}", ms(total)),
    );
}

#[test]
#[ignore]
fn bench_scene_drag_1card_500() {
    run_drag_1card("scene_drag_1card_500", DiagramSpec::tables_500(true), 30);
}

#[test]
#[ignore]
fn bench_scene_drag_1card_2000() {
    run_drag_1card("scene_drag_1card_2000", DiagramSpec::tables_2000(true), 10);
}

#[test]
#[ignore]
fn bench_scene_drag_50cards_snap_2000() {
    let spec = DiagramSpec::tables_2000(true);
    let fixture = build_fixture(spec);
    let filters = ViewFilters::default();
    let viewport = viewport_1280x800();

    let mut controller = SceneController::new();
    controller.viewport = viewport;
    controller.snap.enabled = true;
    controller.snap.to_objects = true;
    controller.sync(&fixture.diagram, &filters);

    let selected: Vec<EntityId> = fixture.entity_ids[..50].to_vec();
    let anchor_entity = selected[0];
    controller.set_selection(selected, Vec::new());

    let card_rect = controller
        .cache
        .card_rect(anchor_entity)
        .expect("anchor card rect");
    let center = card_rect.center();
    controller.camera = Camera::new(Point::new(fx(0.0), fx(0.0)), 0.85);
    let start_screen = controller.camera.world_to_screen(center);

    controller.press(
        start_screen,
        PointerButton::Primary,
        CanvasModifiers::default(),
        &fixture.diagram,
    );
    match &controller.drag {
        DragState::Move { originals, .. } => {
            assert_eq!(originals.len(), 50, "must drag all 50 selected cards");
        }
        other => panic!("expected Move drag for 50 cards, got {other:?}"),
    }

    // Warmup
    controller.move_pointer(
        ScreenPos::new(start_screen.x + 2.0, start_screen.y + 2.0),
        &fixture.diagram,
        &filters,
    );

    let frames = 10;
    let start = Instant::now();
    for frame in 0..frames {
        let screen = ScreenPos::new(
            start_screen.x + 5.0 + frame as f64 * 3.5,
            start_screen.y + 4.0 + frame as f64 * 2.0,
        );
        controller.move_pointer(screen, &fixture.diagram, &filters);
        black_box(&controller.drag_positions);
    }
    let total = start.elapsed();
    let mean_ms = ms(total) / frames as f64;
    report(
        "scene_drag_50cards_snap_2000",
        mean_ms,
        &format!(
            "ms_per_frame frames={frames} total_ms={:.3} dragged=50 guides={}",
            ms(total),
            controller.snap_guides.len()
        ),
    );
}

#[test]
#[ignore]
fn bench_scene_drag_release_commit_500() {
    let spec = DiagramSpec::tables_500(true);
    let mut fixture = build_fixture(spec);
    let filters = ViewFilters::default();
    let viewport = viewport_1280x800();
    let target_entity = fixture.entity_ids[spec.tables_per_area_cols + 2];

    let mut controller = SceneController::new();
    controller.viewport = viewport;
    controller.snap.enabled = false;
    controller.sync(&fixture.diagram, &filters);

    let card_rect = controller
        .cache
        .card_rect(target_entity)
        .expect("target card rect");
    let center = card_rect.center();
    controller.camera = Camera::new(Point::new(center.x - fx(480.0), center.y - fx(300.0)), 0.85);

    let mut run_one = |step: usize| -> Duration {
        let rect = controller
            .cache
            .card_rect(target_entity)
            .expect("target card rect");
        let start_screen = controller.camera.world_to_screen(rect.center());
        let sign = if step.is_multiple_of(2) { 1.0 } else { -1.0 };
        let drop_screen =
            ScreenPos::new(start_screen.x + sign * 28.0, start_screen.y + sign * 16.0);

        controller.press(
            start_screen,
            PointerButton::Primary,
            CanvasModifiers::default(),
            &fixture.diagram,
        );
        controller.move_pointer(drop_screen, &fixture.diagram, &filters);
        black_box(build_controller_frame(
            &mut controller,
            &fixture.diagram,
            &filters,
        ));

        let start = Instant::now();
        let action = controller.release(drop_screen, &fixture.diagram, &filters);
        match action {
            Some(CanvasAction::MoveEntities { moves }) => {
                for (id, pos) in moves {
                    fixture
                        .diagram
                        .layout
                        .positions
                        .insert(id, model_point(pos));
                }
            }
            other => panic!("expected MoveEntities commit action, got {other:?}"),
        }
        let list = build_controller_frame(&mut controller, &fixture.diagram, &filters);
        let elapsed = start.elapsed();
        black_box(list);
        elapsed
    };

    // Warmup
    black_box(run_one(0));

    let iterations = 5;
    let mut samples = Vec::with_capacity(iterations);
    for i in 1..=iterations {
        samples.push(run_one(i));
    }
    let med = median_ms(&mut samples);
    report(
        "scene_drag_release_commit_500",
        med,
        &format!("median_of={iterations}"),
    );
}

#[test]
#[ignore]
fn bench_scene_hover_1000_2000() {
    let fixture = build_fixture(DiagramSpec::tables_2000(true));
    let filters = ViewFilters::default();
    let viewport = viewport_1280x800();

    let mut controller = SceneController::new();
    controller.viewport = viewport;
    controller.sync(&fixture.diagram, &filters);
    let bounds = controller.cache.content_bounds().expect("bounds");
    controller.camera = Camera::default().fit(bounds, viewport, fx(24.0));

    let queries: Vec<ScreenPos> = (0..1000)
        .map(|i| {
            let col = i % 40;
            let row = i / 40;
            ScreenPos::new(20.0 + col as f64 * 31.0, 20.0 + row as f64 * 30.0)
        })
        .collect();

    // Warmup
    for &screen in &queries[..25] {
        controller.move_pointer(screen, &fixture.diagram, &filters);
    }

    let mut hits = 0usize;
    let start = Instant::now();
    for &screen in &queries {
        controller.move_pointer(screen, &fixture.diagram, &filters);
        if controller.hover.is_some() {
            hits += 1;
        }
        black_box(controller.hover);
    }
    let total = start.elapsed();
    let total_ms = ms(total);
    let us_per_query = (total_ms * 1_000.0) / queries.len() as f64;
    report(
        "scene_hover_1000_2000",
        total_ms,
        &format!(
            "queries={} us_per_query={us_per_query:.2} hits={hits}",
            queries.len()
        ),
    );
}

#[test]
#[ignore]
fn bench_scene_marquee_all_2000() {
    let fixture = build_fixture(DiagramSpec::tables_2000(true));
    let filters = ViewFilters::default();
    let viewport = viewport_1280x800();

    let mut controller = SceneController::new();
    controller.viewport = viewport;
    controller.sync(&fixture.diagram, &filters);
    let bounds = controller.cache.content_bounds().expect("bounds");
    let expanded = Rect::from_corners(
        Point::new(bounds.origin.x - fx(500.0), bounds.origin.y - fx(500.0)),
        Point::new(
            bounds.origin.x + bounds.size.w + fx(500.0),
            bounds.origin.y + bounds.size.h + fx(500.0),
        ),
    );
    controller.camera = Camera::default().fit(expanded, viewport, fx(16.0));

    let p0 = controller.camera.world_to_screen(Point::new(
        bounds.origin.x - fx(250.0),
        bounds.origin.y - fx(250.0),
    ));
    let p1 = controller.camera.world_to_screen(Point::new(
        bounds.origin.x + bounds.size.w + fx(250.0),
        bounds.origin.y + bounds.size.h + fx(250.0),
    ));

    let mut run_marquee = || -> (Duration, usize) {
        controller.clear_selection();
        let start = Instant::now();
        controller.press(
            p0,
            PointerButton::Primary,
            CanvasModifiers::default(),
            &fixture.diagram,
        );
        assert!(
            matches!(controller.drag, DragState::Marquee { .. }),
            "expected Marquee drag from empty background"
        );
        controller.move_pointer(p1, &fixture.diagram, &filters);
        let action = controller.release(p1, &fixture.diagram, &filters);
        let elapsed = start.elapsed();
        let count = match action {
            Some(CanvasAction::Select { entities, .. }) => entities.len(),
            other => panic!("expected Select action from marquee, got {other:?}"),
        };
        assert_eq!(count, 2000, "marquee must select all 2,000 cards");
        black_box(count);
        (elapsed, count)
    };

    // Warmup
    black_box(run_marquee());

    let iterations = 5;
    let mut samples = Vec::with_capacity(iterations);
    for _ in 0..iterations {
        let (d, _) = run_marquee();
        samples.push(d);
    }
    let med = median_ms(&mut samples);
    report(
        "scene_marquee_all_2000",
        med,
        &format!("median_of={iterations} selected=2000"),
    );
}

#[test]
#[ignore]
fn bench_scene_primitives_overview_500() {
    let fixture = build_fixture(DiagramSpec::tables_500(true));
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();
    let viewport = viewport_1280x800();
    let empty_drag = BTreeMap::new();
    let options = SceneOptions::default();

    let mut cache = SceneCache::new();
    cache.sync_scene(&fixture.diagram, &filters, &vis, &preview);
    let bounds = cache.content_bounds().expect("bounds");
    let camera = Camera::default().fit(bounds, viewport, fx(24.0));
    let view = SceneView {
        selection: &[],
        selected_relationships: &[],
        hover: None,
        drag_positions: &empty_drag,
        marquee: None,
        connect: None,
        connect_target: None,
        cursors: Vec::new(),
        filters: &filters,
    };
    let draw_list = build_scene_with_options(
        &fixture.diagram,
        &camera,
        viewport,
        view,
        &options,
        &mut cache,
    );
    assert_eq!(draw_list.cards.len(), 500);

    // Warmup
    black_box(build_primitives(&draw_list));

    let iterations = 10;
    let mut samples = Vec::with_capacity(iterations);
    let mut prim_count = 0usize;
    for _ in 0..iterations {
        let start = Instant::now();
        let prims = build_primitives(&draw_list);
        let elapsed = start.elapsed();
        prim_count = prims.len();
        black_box(prims);
        samples.push(elapsed);
    }
    let med = median_ms(&mut samples);
    report(
        "scene_primitives_overview_500",
        med,
        &format!("median_of={iterations} primitives={prim_count}"),
    );
}

#[test]
#[ignore]
fn bench_scene_content_bounds_2000() {
    let fixture = build_fixture(DiagramSpec::tables_2000(true));
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();

    let mut cache = SceneCache::new();
    cache.sync_scene(&fixture.diagram, &filters, &vis, &preview);

    // Warmup
    black_box(cache.content_bounds());

    let calls = 100;
    let start = Instant::now();
    for _ in 0..calls {
        let bounds = cache.content_bounds().expect("content bounds");
        black_box(bounds);
    }
    let total = start.elapsed();
    let total_ms = ms(total);
    let us_per_call = (total_ms * 1_000.0) / calls as f64;
    report(
        "scene_content_bounds_2000",
        total_ms,
        &format!("calls={calls} us_per_call={us_per_call:.2}"),
    );
}
