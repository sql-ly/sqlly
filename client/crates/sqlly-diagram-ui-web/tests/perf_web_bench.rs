//! Deterministic release benchmarks for `sqlly-diagram-ui-web` Canvas2D op emission.
//!
//! Run with:
//! `cargo test --release -p sqlly-diagram-ui-web --test perf_web_bench -- --ignored --nocapture --test-threads=1`

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use sqlly_diagram_geometry::{Camera, Fixed, Point, Size};
use sqlly_diagram_model::{
    Area, AreaId, Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, Diagram,
    DiagramId, DiagramLayout, Dialect, Entity, EntityId, EntityKind, LogicalPx, NameComparison,
    Note, NoteId, Point as ModelPoint, Provenance, Rect as ModelRect, Relationship, RelationshipId,
    RelationshipKind, Rgba8, Schema, SchemaId, Severity, Size as ModelSize, ViewFilters, validate,
};
use sqlly_diagram_scene::{
    DragPreview, SceneCache, SceneOptions, SceneView, VisibilityOptions, build_scene_with_options,
};
use sqlly_diagram_ui_web::emit_canvas2d_ops;

const CARD_W: f64 = 220.0;
const CARD_H: f64 = 240.0;
const CELL_W: f64 = 320.0;
const CELL_H: f64 = 280.0;
const AREA_PAD: f64 = 24.0;
const AREA_GAP: f64 = 100.0;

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

fn px(v: f64) -> LogicalPx {
    LogicalPx::from_f64(v).expect("coordinate in range")
}

fn fx(v: f64) -> Fixed {
    Fixed::from_f64(v).expect("fixed in range")
}

fn uid(tag: u128, index: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128((tag << 64) | (index + 1))
}

fn build_diagram_500() -> Diagram {
    let area_grid_cols = 5usize;
    let area_grid_rows = 2usize;
    let tables_per_area_cols = 5usize;
    let tables_per_area_rows = 10usize;
    let area_count = area_grid_cols * area_grid_rows;
    let tables_per_area = tables_per_area_cols * tables_per_area_rows;
    let table_count = area_count * tables_per_area;

    let diagram_id = DiagramId::new(uid(1, 0));
    let mut diagram = Diagram::new(diagram_id, "web-perf-bench-500", Dialect::Postgres);

    let schema_ids: Vec<SchemaId> = (0..area_count)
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

    let area_w = tables_per_area_cols as f64 * CELL_W - (CELL_W - CARD_W) + 2.0 * AREA_PAD;
    let area_h = tables_per_area_rows as f64 * CELL_H - (CELL_H - CARD_H) + 2.0 * AREA_PAD;

    let mut positions = BTreeMap::new();
    let mut sizes = BTreeMap::new();
    let mut area_members: Vec<Vec<EntityId>> = vec![Vec::new(); area_count];

    for (e, &entity_id) in entity_ids.iter().enumerate() {
        let area_idx = e / tables_per_area;
        let local_idx = e % tables_per_area;
        let ac = area_idx % area_grid_cols;
        let ar = area_idx / area_grid_cols;
        let tc = local_idx % tables_per_area_cols;
        let tr = local_idx / tables_per_area_cols;

        let area_x = ac as f64 * (area_w + AREA_GAP);
        let area_y = ar as f64 * (area_h + AREA_GAP);
        let x = area_x + AREA_PAD + tc as f64 * CELL_W;
        let y = area_y + AREA_PAD + tr as f64 * CELL_H;

        positions.insert(entity_id, ModelPoint { x: px(x), y: px(y) });
        sizes.insert(
            entity_id,
            ModelSize {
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
    let stride = tables_per_area_cols;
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
        let ac = a % area_grid_cols;
        let ar = a / area_grid_cols;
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

    diagram
}

fn viewport_1280x800() -> Size {
    Size::new(fx(1280.0), fx(800.0))
}

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1_000.0
}

fn report(name: &str, value_ms: f64, extra: &str) {
    println!("BENCH|{name}|{value_ms:.3}|{extra}");
}

#[test]
#[ignore]
fn bench_web_canvas2d_zoomed_in_500() {
    let diagram = build_diagram_500();
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();
    let viewport = viewport_1280x800();
    let empty_drag = BTreeMap::new();
    let options = SceneOptions::default();

    let mut cache = SceneCache::new();
    cache.sync_scene(&diagram, &filters, &vis, &preview);

    let zoom = 1.0;
    let base_x = 120.0;
    let base_y = 120.0;

    // Warmup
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
        let draw_list =
            build_scene_with_options(&diagram, &camera, viewport, view, &options, &mut cache);
        black_box(emit_canvas2d_ops(&draw_list));
    }

    let frames = 20;
    let mut total_ops = 0usize;
    let mut total_cards = 0usize;
    let mut emit_total = Duration::ZERO;

    let start = Instant::now();
    for frame in 0..frames {
        let camera = Camera::new(
            Point::new(
                fx(base_x + frame as f64 * 28.0),
                fx(base_y + frame as f64 * 16.0),
            ),
            zoom,
        );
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
        let draw_list =
            build_scene_with_options(&diagram, &camera, viewport, view, &options, &mut cache);
        total_cards += draw_list.cards.len();

        let emit_start = Instant::now();
        let ops = emit_canvas2d_ops(&draw_list);
        emit_total += emit_start.elapsed();

        total_ops += ops.len();
        black_box(ops);
    }
    let total = start.elapsed();

    let mean_ms = ms(total) / frames as f64;
    let mean_emit_ms = ms(emit_total) / frames as f64;
    let avg_ops = total_ops / frames;
    let avg_cards = total_cards as f64 / frames as f64;
    report(
        "web_canvas2d_zoomed_in_500",
        mean_ms,
        &format!(
            "ms_per_frame frames={frames} total_ms={:.3} emit_only_ms={mean_emit_ms:.3} avg_ops={avg_ops} avg_cards={avg_cards:.1}",
            ms(total)
        ),
    );
}

#[test]
#[ignore]
fn bench_web_canvas2d_overview_500() {
    let diagram = build_diagram_500();
    let filters = ViewFilters::default();
    let vis = VisibilityOptions::default();
    let preview = DragPreview::default();
    let viewport = viewport_1280x800();
    let empty_drag = BTreeMap::new();
    let options = SceneOptions::default();

    let mut cache = SceneCache::new();
    cache.sync_scene(&diagram, &filters, &vis, &preview);
    let bounds = cache.content_bounds().expect("content bounds");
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
        let draw_list =
            build_scene_with_options(&diagram, &camera, viewport, view, &options, &mut cache);
        assert_eq!(draw_list.cards.len(), 500);
        black_box(emit_canvas2d_ops(&draw_list));
    }

    let frames = 10;
    let mut last_ops = 0usize;
    let mut emit_total = Duration::ZERO;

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
        let draw_list =
            build_scene_with_options(&diagram, &camera, viewport, view, &options, &mut cache);

        let emit_start = Instant::now();
        let ops = emit_canvas2d_ops(&draw_list);
        emit_total += emit_start.elapsed();

        last_ops = ops.len();
        black_box(ops);
    }
    let total = start.elapsed();

    let mean_ms = ms(total) / frames as f64;
    let mean_emit_ms = ms(emit_total) / frames as f64;
    report(
        "web_canvas2d_overview_500",
        mean_ms,
        &format!(
            "ms_per_frame frames={frames} total_ms={:.3} emit_only_ms={mean_emit_ms:.3} ops={last_ops} cards=500",
            ms(total)
        ),
    );
}
