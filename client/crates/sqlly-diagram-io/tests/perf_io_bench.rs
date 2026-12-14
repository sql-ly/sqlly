//! Deterministic, reproducible release benchmarks for `sqlly-diagram-io` on a
//! 500-table canonical diagram (5,000 columns, 750 FKs, 10 schemas, 10 areas,
//! 20 notes, 500 indexes, 200 unique/check constraints).
//!
//! Run with:
//! `cargo test --release --all-features -p sqlly-diagram-io --test perf_io_bench -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use sqlly_diagram_io::container::{self, Codec, Manifest};
use sqlly_diagram_io::dbml::{emit_dbml, import_dbml, sync_dbml};
use sqlly_diagram_io::json::{from_pretty_json, to_pretty_json};
use sqlly_diagram_io::sql::{SeededIds, emit_ddl, import_ddl};
use sqlly_diagram_io::{SvgExportOptions, export_svg};
use sqlly_diagram_model::validation::{Severity, validate};
use sqlly_diagram_model::{
    Area, AreaId, Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind,
    DefaultExpr, Diagram, DiagramId, Dialect, DisplayMode, EnforcementMeta, Entity, EntityId,
    EntityKind, GenerationKind, Index, IndexId, IndexKey, LogicalPx, NameComparison, Note,
    NoteAnchor, NoteId, NoteStyle, Point, Provenance, Rect, ReferentialAction, Relationship,
    RelationshipId, RelationshipKind, Rgba8, Schema, SchemaId, Size, SortDirection,
};
use uuid::Uuid;

const NUM_SCHEMAS: usize = 10;
const TABLES_PER_SCHEMA: usize = 50;
const NUM_TABLES: usize = NUM_SCHEMAS * TABLES_PER_SCHEMA; // 500
const NUM_AREAS: usize = 10;
const NUM_NOTES: usize = 20;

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

/// Builds a deterministic, valid 500-table PostgreSQL diagram with:
/// - 10 schemas (50 tables each)
/// - 500 tables, 10 columns each (5,000 columns total)
/// - 500 primary keys
/// - 750 foreign keys (constraints + matching relationships)
/// - 500 secondary B-tree indexes
/// - 100 unique constraints + 100 check constraints (200 total)
/// - 10 areas (one per schema, 50 tables each)
/// - 20 notes (anchored to entities, anchored to columns, and free-standing)
/// - Complete valid layout positions, sizes, display modes, and z-order
fn build_500_table_diagram() -> (Diagram, Vec<EntityId>) {
    let diagram_id = DiagramId::from(det_uuid(0x10, 0, 1));
    let mut diagram = Diagram::new(diagram_id, "perf_io_500_tables", Dialect::Postgres);

    // 10 schemas
    let mut schema_ids = Vec::with_capacity(NUM_SCHEMAS);
    for s in 0..NUM_SCHEMAS {
        let schema_id = SchemaId::from(det_uuid(0x20, s as u32, 0));
        diagram.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: format!("schema_{s:02}"),
                comment: Some(format!("Domain schema {s:02}")),
                comparison: NameComparison::from_dialect(Dialect::Postgres),
            },
        );
        schema_ids.push(schema_id);
    }

    // Pre-allocate deterministic EntityIds and key ColumnIds so FK wiring is single-pass.
    let entity_ids: Vec<EntityId> = (0..NUM_TABLES)
        .map(|i| EntityId::from(det_uuid(0x30, i as u32, 0)))
        .collect();
    let id_col_ids: Vec<ColumnId> = (0..NUM_TABLES)
        .map(|i| ColumnId::from(det_uuid(0x40, i as u32, 0)))
        .collect();
    let parent_col_ids: Vec<ColumnId> = (0..NUM_TABLES)
        .map(|i| ColumnId::from(det_uuid(0x40, i as u32, 1)))
        .collect();
    let secondary_col_ids: Vec<ColumnId> = (0..NUM_TABLES)
        .map(|i| ColumnId::from(det_uuid(0x40, i as u32, 2)))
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
            ColumnId::from(det_uuid(0x40, i as u32, 3)),
            ColumnId::from(det_uuid(0x40, i as u32, 4)),
            ColumnId::from(det_uuid(0x40, i as u32, 5)),
            ColumnId::from(det_uuid(0x40, i as u32, 6)),
            ColumnId::from(det_uuid(0x40, i as u32, 7)),
            ColumnId::from(det_uuid(0x40, i as u32, 8)),
            ColumnId::from(det_uuid(0x40, i as u32, 9)),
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
                comment: Some("Surrogate primary key".to_owned()),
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

        let mut constraints = BTreeMap::new();
        let enforcement = EnforcementMeta {
            enforced: true,
            validated: true,
        };

        // Primary key constraint on `id`.
        let pk_id = ConstraintId::from(det_uuid(0x50, i as u32, 0));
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

        // 100 Unique constraints (tables 0..100) + 100 Check constraints (tables 100..200) = 200 total.
        if i < 100 {
            let uq_id = ConstraintId::from(det_uuid(0x50, i as u32, 1));
            constraints.insert(
                uq_id,
                Constraint {
                    id: uq_id,
                    kind: ConstraintKind::Unique,
                    columns: vec![col_ids[3]],
                    name: Some(format!("uq_table_{i:03}_code")),
                    expression: None,
                    enforcement,
                },
            );
        } else if i < 200 {
            let ck_id = ConstraintId::from(det_uuid(0x50, i as u32, 2));
            constraints.insert(
                ck_id,
                Constraint {
                    id: ck_id,
                    kind: ConstraintKind::Check,
                    columns: vec![col_ids[5]],
                    name: Some(format!("ck_table_{i:03}_amount")),
                    expression: Some("amount >= 0".to_owned()),
                    enforcement,
                },
            );
        }

        // Foreign keys: 499 parent FKs (i in 1..500 -> i - 1) + 251 secondary FKs (i in 2..253 -> i - 2) = 750 FKs.
        if i >= 1 {
            let target_idx = i - 1;
            let fk_id = ConstraintId::from(det_uuid(0x51, i as u32, 0));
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
            let rel_id = RelationshipId::from(det_uuid(0x60, fk_counter, 0));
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
            let fk_id = ConstraintId::from(det_uuid(0x51, i as u32, 1));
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
            let rel_id = RelationshipId::from(det_uuid(0x60, fk_counter, 1));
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

        // 1 secondary index per table = 500 indexes total.
        let mut indexes = BTreeMap::new();
        let idx_id = IndexId::from(det_uuid(0x70, i as u32, 0));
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
                comment: Some(format!("Table {i:03} in schema_{schema_idx:02}")),
                definition: None,
                source_identity: None,
            },
        );

        // Grid layout: 10 schema bands stacked vertically, 5 rows x 10 cols per schema band.
        let local_idx = i % TABLES_PER_SCHEMA;
        let col_slot = local_idx % 10;
        let row_slot = local_idx / 10;
        let band_y = (schema_idx as f64) * 2000.0;
        let x = 80.0 + (col_slot as f64) * 320.0;
        let y = 80.0 + band_y + (row_slot as f64) * 360.0;
        diagram
            .layout
            .positions
            .insert(entity_id, Point::new(px(x), px(y)));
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

    // 10 areas (one per schema, covering that schema's 50 tables).
    let palette = [
        Rgba8::new(59, 130, 246, 40),
        Rgba8::new(16, 185, 129, 40),
        Rgba8::new(245, 158, 11, 40),
        Rgba8::new(139, 92, 246, 40),
        Rgba8::new(236, 72, 153, 40),
    ];
    for a in 0..NUM_AREAS {
        let area_id = AreaId::from(det_uuid(0x80, a as u32, 0));
        let start = a * TABLES_PER_SCHEMA;
        let members = entity_ids[start..start + TABLES_PER_SCHEMA].to_vec();
        let band_y = (a as f64) * 2000.0;
        diagram.areas.insert(
            area_id,
            Area {
                id: area_id,
                parent: None,
                name: format!("area_{a:02}"),
                color: palette[a % palette.len()],
                members,
                rect: Rect::new(
                    Point::new(px(40.0), px(40.0 + band_y)),
                    Size::new(px(3280.0), px(1880.0)),
                ),
                collapsed: false,
            },
        );
    }

    // 20 notes (10 entity-anchored, 5 column-anchored, 5 free-standing).
    for n in 0..NUM_NOTES {
        let note_id = NoteId::from(det_uuid(0x90, n as u32, 0));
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
                text: format!("Design note #{n:02}: deterministic benchmark annotation."),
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

    // Verify counts and canonical model validity.
    assert_eq!(diagram.schemas.len(), NUM_SCHEMAS);
    assert_eq!(diagram.entities.len(), NUM_TABLES);
    let total_cols: usize = diagram.entities.values().map(|e| e.columns.len()).sum();
    assert_eq!(total_cols, 5_000);
    assert_eq!(diagram.relationships.len(), 750);
    assert_eq!(diagram.areas.len(), NUM_AREAS);
    assert_eq!(diagram.notes.len(), NUM_NOTES);

    let diagnostics = validate(&diagram);
    let errors: Vec<_> = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert!(
        errors.is_empty(),
        "500-table benchmark diagram failed validation with {} error(s): {:?}",
        errors.len(),
        &errors[..errors.len().min(5)]
    );

    (diagram, entity_ids)
}

/// Builds a modified DBML string where 5 tables have an added column and an altered column type.
fn build_modified_dbml_5_tables(base_diagram: &Diagram, entity_ids: &[EntityId]) -> String {
    let mut modified = base_diagram.clone();
    for (idx, &table_slot) in [10usize, 110, 210, 310, 410].iter().enumerate() {
        let entity_id = entity_ids[table_slot];
        let entity = modified.entities.get_mut(&entity_id).expect("table exists");

        // Alter the `name` column length from 200 -> 255.
        let name_col_id = entity.columns[4];
        if let Some(col) = entity.column_data.get_mut(&name_col_id) {
            col.raw_type = "varchar(255)".to_owned();
            col.length = Some(255);
        }

        // Append a new column `sync_tag`.
        let new_col_id = ColumnId::from(det_uuid(0xF0, table_slot as u32, idx as u32));
        entity.columns.push(new_col_id);
        entity.column_data.insert(
            new_col_id,
            Column {
                id: new_col_id,
                name: "sync_tag".to_owned(),
                ordinal: 10,
                normalized_type: "character varying".to_owned(),
                raw_type: "varchar(32)".to_owned(),
                length: Some(32),
                precision: None,
                scale: None,
                nullable: true,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
        );
    }
    emit_dbml(&modified).dbml
}

#[test]
#[ignore = "release performance benchmark; run with --release --all-features -- --ignored --nocapture"]
fn perf_io_bench_500() {
    let (diagram, entity_ids) = build_500_table_diagram();

    // 1. io_sql_emit_500
    let t0 = Instant::now();
    let ddl_emission = emit_ddl(black_box(&diagram), Dialect::Postgres);
    let elapsed = t0.elapsed();
    let ddl_text = black_box(ddl_emission.sql);
    assert!(!ddl_text.is_empty());
    report_bench(
        "io_sql_emit_500",
        elapsed,
        &format!(
            "bytes={} diags={}",
            ddl_text.len(),
            ddl_emission.diagnostics.len()
        ),
    );

    // 2. io_sql_import_500
    let mut sql_ids = SeededIds::new(det_uuid(0xA1, 0, 1));
    let import_sql_id = DiagramId::from(det_uuid(0xA1, 0, 2));
    let t0 = Instant::now();
    let sql_import = import_ddl(
        black_box(&ddl_text),
        Dialect::Postgres,
        import_sql_id,
        "reimported_sql_500",
        &mut sql_ids,
        None,
    );
    let elapsed = t0.elapsed();
    let sql_import = black_box(sql_import);
    assert_eq!(sql_import.diagram.entities.len(), NUM_TABLES);
    report_bench(
        "io_sql_import_500",
        elapsed,
        &format!(
            "entities={} rels={} diags={}",
            sql_import.diagram.entities.len(),
            sql_import.diagram.relationships.len(),
            sql_import.diagnostics.len()
        ),
    );

    // 3. io_dbml_emit_500
    let t0 = Instant::now();
    let dbml_emission = emit_dbml(black_box(&diagram));
    let elapsed = t0.elapsed();
    let dbml_text = black_box(dbml_emission.dbml);
    assert!(!dbml_text.is_empty());
    report_bench(
        "io_dbml_emit_500",
        elapsed,
        &format!(
            "bytes={} diags={}",
            dbml_text.len(),
            dbml_emission.diagnostics.len()
        ),
    );

    // 4. io_dbml_import_500
    let mut dbml_ids = SeededIds::new(det_uuid(0xA2, 0, 1));
    let import_dbml_id = DiagramId::from(det_uuid(0xA2, 0, 2));
    let t0 = Instant::now();
    let dbml_import = import_dbml(
        black_box(&dbml_text),
        Dialect::Postgres,
        import_dbml_id,
        "reimported_dbml_500",
        &mut dbml_ids,
        None,
    );
    let elapsed = t0.elapsed();
    let dbml_import = black_box(dbml_import);
    assert_eq!(dbml_import.diagram.entities.len(), NUM_TABLES);
    report_bench(
        "io_dbml_import_500",
        elapsed,
        &format!(
            "entities={} rels={} diags={}",
            dbml_import.diagram.entities.len(),
            dbml_import.diagram.relationships.len(),
            dbml_import.diagnostics.len()
        ),
    );

    // 5. io_dbml_sync_500 (5 modified tables against existing 500-table diagram)
    let modified_dbml = build_modified_dbml_5_tables(&diagram, &entity_ids);
    let t0 = Instant::now();
    let sync_result = sync_dbml(black_box(&diagram), black_box(&modified_dbml));
    let elapsed = t0.elapsed();
    let sync_result = black_box(sync_result);
    assert_eq!(sync_result.diagram.entities.len(), NUM_TABLES);
    assert_eq!(sync_result.diff.columns_added, 5);
    report_bench(
        "io_dbml_sync_500",
        elapsed,
        &format!(
            "entities_updated={} cols_added={} diags={}",
            sync_result.diff.entities_updated,
            sync_result.diff.columns_added,
            sync_result.diagnostics.len()
        ),
    );

    // 6. io_svg_export_500
    let svg_opts = SvgExportOptions::default();
    let t0 = Instant::now();
    let svg_text = export_svg(black_box(&diagram), black_box(&svg_opts)).expect("export_svg");
    let elapsed = t0.elapsed();
    let svg_text = black_box(svg_text);
    assert!(svg_text.contains("<svg"));
    report_bench(
        "io_svg_export_500",
        elapsed,
        &format!("bytes={}", svg_text.len()),
    );

    // 7. io_json_export_500
    let t0 = Instant::now();
    let json_text = to_pretty_json(black_box(&diagram));
    let elapsed = t0.elapsed();
    let json_text = black_box(json_text);
    assert!(!json_text.is_empty());
    report_bench(
        "io_json_export_500",
        elapsed,
        &format!("bytes={}", json_text.len()),
    );

    // 8. io_json_import_500
    let t0 = Instant::now();
    let json_diagram = from_pretty_json(black_box(&json_text)).expect("from_pretty_json");
    let elapsed = t0.elapsed();
    let json_diagram = black_box(json_diagram);
    assert_eq!(json_diagram.entities.len(), NUM_TABLES);
    report_bench(
        "io_json_import_500",
        elapsed,
        &format!(
            "entities={} rels={}",
            json_diagram.entities.len(),
            json_diagram.relationships.len()
        ),
    );

    // 9. io_container_encode_500 (Zstd)
    let manifest = Manifest::build(&diagram, "perf-io-bench", Codec::Zstd);
    let t0 = Instant::now();
    let encoded = container::encode(black_box(&diagram), black_box(&manifest), Codec::Zstd)
        .expect("container::encode with Zstd (run with --all-features)");
    let elapsed = t0.elapsed();
    let encoded = black_box(encoded);
    assert!(!encoded.is_empty());
    report_bench(
        "io_container_encode_500",
        elapsed,
        &format!("bytes={}", encoded.len()),
    );

    // 10. io_container_decode_500
    let t0 = Instant::now();
    let (decoded_diagram, decoded_manifest) =
        container::decode(black_box(&encoded)).expect("container::decode");
    let elapsed = t0.elapsed();
    let (decoded_diagram, decoded_manifest) = black_box((decoded_diagram, decoded_manifest));
    assert_eq!(decoded_diagram.entities.len(), NUM_TABLES);
    assert_eq!(decoded_manifest.name, diagram.name);
    report_bench(
        "io_container_decode_500",
        elapsed,
        &format!(
            "entities={} rels={}",
            decoded_diagram.entities.len(),
            decoded_diagram.relationships.len()
        ),
    );
}
