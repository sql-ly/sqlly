//! Deterministic, reproducible release benchmarks for
//! `sqlly-diagram-introspection` on a 500-table catalog snapshot (5,000
//! columns, 750 FKs, 10 schemas, 20 custom types).
//!
//! Run with:
//! `cargo test --release --all-features -p sqlly-diagram-introspection --test perf_introspection_bench -- --ignored --nocapture`

use std::collections::BTreeMap;
use std::hint::black_box;
use std::time::{Duration, Instant};

use sqlly_diagram_introspection::{
    CatalogRef, EditPolicy, ImportDiagnostics, ImportResult, ImportedColumn, ImportedConstraint,
    ImportedConstraintKind, ImportedCustomType, ImportedIndex, ImportedIndexKey, ImportedReference,
    ImportedTable, MetadataCoverage, RefreshInput, RefreshPolicy, RefreshSelection,
    SourceProvenance, apply_refresh_plan, materialize_diagram, plan_refresh,
};
use sqlly_diagram_model::{
    CustomTypeKind, DefaultExpr, DiagramId, Dialect, EnforcementMeta, GenerationKind, LogicalPx,
    Note, NoteAnchor, NoteId, NoteStyle, Point, Rect, ReferentialAction, Rgba8, Severity, Size,
    SortDirection,
};
use uuid::Uuid;

const NUM_SCHEMAS: usize = 10;
const TABLES_PER_SCHEMA: usize = 50;
const NUM_TABLES: usize = NUM_SCHEMAS * TABLES_PER_SCHEMA; // 500
const NUM_CUSTOM_TYPES: usize = 20;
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

fn schema_name(table_idx: usize) -> String {
    format!("schema_{:02}", table_idx / TABLES_PER_SCHEMA)
}

fn table_name(table_idx: usize) -> String {
    format!("table_{table_idx:03}")
}

fn qualified_table(table_idx: usize) -> String {
    format!("{}.{}", schema_name(table_idx), table_name(table_idx))
}

fn build_imported_table(table_idx: usize, modified: bool) -> ImportedTable {
    let schema = schema_name(table_idx);
    let name = table_name(table_idx);
    let enforcement = EnforcementMeta {
        enforced: true,
        validated: true,
    };

    let mut columns = vec![
        ImportedColumn {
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
            comment: Some("Primary key".to_owned()),
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
            name: "name".to_owned(),
            ordinal: 4,
            normalized_type: "character varying".to_owned(),
            raw_type: if modified {
                "varchar(255)".to_owned()
            } else {
                "varchar(200)".to_owned()
            },
            length: Some(if modified { 255 } else { 200 }),
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: None,
            collation: None,
            comment: None,
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
        ImportedColumn {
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
            source_line: None,
        },
    ];

    if modified {
        columns.push(ImportedColumn {
            name: "refresh_added_col".to_owned(),
            ordinal: 10,
            normalized_type: "character varying".to_owned(),
            raw_type: "varchar(64)".to_owned(),
            length: Some(64),
            precision: None,
            scale: None,
            nullable: true,
            default: None,
            generation: None,
            collation: None,
            comment: Some("Added in fresh introspection".to_owned()),
            source_line: None,
        });
    }

    let mut constraints = vec![ImportedConstraint {
        name: Some(format!("pk_table_{table_idx:03}")),
        kind: ImportedConstraintKind::PrimaryKey,
        columns: vec!["id".to_owned()],
        references: None,
        expression: None,
        on_delete: None,
        on_update: None,
        enforcement,
        source_line: None,
    }];

    // 100 Unique + 100 Check constraints.
    if table_idx < 100 {
        constraints.push(ImportedConstraint {
            name: Some(format!("uq_table_{table_idx:03}_code")),
            kind: ImportedConstraintKind::Unique,
            columns: vec!["code".to_owned()],
            references: None,
            expression: None,
            on_delete: None,
            on_update: None,
            enforcement,
            source_line: None,
        });
    } else if table_idx < 200 {
        constraints.push(ImportedConstraint {
            name: Some(format!("ck_table_{table_idx:03}_amount")),
            kind: ImportedConstraintKind::Check,
            columns: vec!["amount".to_owned()],
            references: None,
            expression: Some("amount >= 0".to_owned()),
            on_delete: None,
            on_update: None,
            enforcement,
            source_line: None,
        });
    }

    // 499 parent FKs (1..500 -> i - 1) + 251 secondary FKs (2..253 -> i - 2) = 750 FKs.
    if table_idx >= 1 {
        constraints.push(ImportedConstraint {
            name: Some(format!("fk_table_{table_idx:03}_parent")),
            kind: ImportedConstraintKind::ForeignKey,
            columns: vec!["parent_id".to_owned()],
            references: Some(ImportedReference {
                table: qualified_table(table_idx - 1),
                columns: vec!["id".to_owned()],
            }),
            expression: None,
            on_delete: Some(ReferentialAction::SetNull),
            on_update: Some(ReferentialAction::NoAction),
            enforcement,
            source_line: None,
        });
    }
    if (2..253).contains(&table_idx) {
        constraints.push(ImportedConstraint {
            name: Some(format!("fk_table_{table_idx:03}_secondary")),
            kind: ImportedConstraintKind::ForeignKey,
            columns: vec!["secondary_id".to_owned()],
            references: Some(ImportedReference {
                table: qualified_table(table_idx - 2),
                columns: vec!["id".to_owned()],
            }),
            expression: None,
            on_delete: Some(ReferentialAction::Restrict),
            on_update: Some(ReferentialAction::Cascade),
            enforcement,
            source_line: None,
        });
    }

    let indexes = vec![ImportedIndex {
        name: format!("idx_table_{table_idx:03}_code_status"),
        primary: false,
        method: Some("btree".to_owned()),
        keys: vec![
            ImportedIndexKey {
                column: Some("code".to_owned()),
                direction: Some(SortDirection::Asc),
                expression: None,
            },
            ImportedIndexKey {
                column: Some("status".to_owned()),
                direction: Some(SortDirection::Desc),
                expression: None,
            },
        ],
        includes: Vec::new(),
        predicate: None,
        unique: false,
        vendor_properties: BTreeMap::new(),
        source_line: None,
    }];

    let provenance = SourceProvenance::fingerprinted(
        Some(format!("pg-rel-{}", 16_384 + table_idx)),
        Some(&schema),
        &name,
        &(&columns, &constraints, &indexes),
    );

    ImportedTable {
        schema: Some(schema),
        name,
        provenance,
        columns,
        constraints,
        indexes,
        comment: Some(format!("Catalog table {table_idx:03}")),
        coverage: MetadataCoverage::Complete,
    }
}

fn build_custom_types() -> Vec<ImportedCustomType> {
    let mut types = Vec::with_capacity(NUM_CUSTOM_TYPES);
    for t in 0..NUM_CUSTOM_TYPES {
        let schema = format!("schema_{:02}", t / 2);
        let name = format!("custom_type_{t:02}");
        let (kind, definition) = if t % 2 == 0 {
            (
                CustomTypeKind::Enum,
                Some("('draft', 'active', 'archived')".to_owned()),
            )
        } else {
            (
                CustomTypeKind::Domain,
                Some("varchar(64) CHECK (VALUE <> '')".to_owned()),
            )
        };
        let provenance = SourceProvenance::fingerprinted(
            Some(format!("pg-type-{}", 20_000 + t)),
            Some(&schema),
            &name,
            &(&kind, &definition),
        );
        types.push(ImportedCustomType {
            schema: Some(schema),
            name,
            kind,
            definition,
            dependencies: Vec::new(),
            provenance,
        });
    }
    types
}

/// Builds a deterministic 500-table `ImportResult` (5,000 cols, 750 FKs, 10 schemas, 20 custom types).
fn build_500_table_import_result() -> ImportResult {
    let tables: Vec<ImportedTable> = (0..NUM_TABLES)
        .map(|i| build_imported_table(i, false))
        .collect();
    let custom_types = build_custom_types();
    let result = ImportResult::new(
        CatalogRef::new(Dialect::Postgres, "perf_catalog"),
        tables,
        Vec::new(),
        custom_types,
        Vec::new(),
        ImportDiagnostics::default(),
    );

    assert_eq!(result.tables.len(), NUM_TABLES);
    let col_count: usize = result.tables.iter().map(|t| t.columns.len()).sum();
    assert_eq!(col_count, 5_000);
    let fk_count: usize = result
        .tables
        .iter()
        .flat_map(|t| &t.constraints)
        .filter(|c| c.kind == ImportedConstraintKind::ForeignKey)
        .count();
    assert_eq!(fk_count, 750);
    assert_eq!(result.custom_types.len(), NUM_CUSTOM_TYPES);
    result
}

/// Builds a refreshed `ImportResult` where:
/// - 5 tables (indices 10, 110, 210, 310, 410) have an added column and an altered column type
/// - 5 tables (indices 495..500) were removed from the source database
fn build_refreshed_import_result() -> ImportResult {
    let modified_set = [10usize, 110, 210, 310, 410];
    let tables: Vec<ImportedTable> = (0..(NUM_TABLES - 5))
        .map(|i| build_imported_table(i, modified_set.contains(&i)))
        .collect();
    let custom_types = build_custom_types();
    ImportResult::new(
        CatalogRef::new(Dialect::Postgres, "perf_catalog"),
        tables,
        Vec::new(),
        custom_types,
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

#[test]
#[ignore = "release performance benchmark; run with --release --all-features -- --ignored --nocapture"]
fn perf_introspection_bench_500() {
    let baseline = build_500_table_import_result();
    let fresh = build_refreshed_import_result();
    let diagram_id = DiagramId::from(det_uuid(0xB0, 0, 1));

    // 1. introspection_materialize_500
    let t0 = Instant::now();
    let materialized = materialize_diagram(black_box(&baseline), diagram_id, "perf_500");
    let elapsed = t0.elapsed();
    let materialized = black_box(materialized);
    assert!(
        materialized.is_valid(),
        "materialized diagram had validation errors: {:?}",
        materialized
            .validation
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .take(5)
            .collect::<Vec<_>>()
    );
    assert_eq!(materialized.diagram.schemas.len(), NUM_SCHEMAS);
    assert_eq!(materialized.diagram.entities.len(), NUM_TABLES);
    assert_eq!(materialized.diagram.relationships.len(), 750);
    assert_eq!(materialized.diagram.custom_types.len(), NUM_CUSTOM_TYPES);
    report_bench(
        "introspection_materialize_500",
        elapsed,
        &format!(
            "entities={} rels={} types={}",
            materialized.diagram.entities.len(),
            materialized.diagram.relationships.len(),
            materialized.diagram.custom_types.len()
        ),
    );

    // Attach 20 notes to the materialized diagram (10 entity-anchored, 5 column-anchored, 5 free).
    let mut diagram_with_notes = materialized.diagram.clone();
    let sorted_entity_ids: Vec<_> = diagram_with_notes.entities.keys().copied().collect();
    for n in 0..NUM_NOTES {
        let note_id = NoteId::from(det_uuid(0xB1, n as u32, 0));
        let anchor = if n < 10 {
            Some(NoteAnchor::Entity(sorted_entity_ids[n * 20]))
        } else if n < 15 {
            let eid = sorted_entity_ids[n * 20 + 1];
            let cid = diagram_with_notes.entities[&eid].columns[0];
            Some(NoteAnchor::Column(eid, cid))
        } else {
            None
        };
        diagram_with_notes.notes.insert(
            note_id,
            Note {
                id: note_id,
                text: format!("Introspection benchmark note #{n:02}"),
                anchor,
                style: NoteStyle {
                    color: Rgba8::new(254, 243, 199, 255),
                    font_size: px(13.0),
                },
                rect: Rect::new(
                    Point::new(px(100.0), px(100.0 + (n as f64) * 120.0)),
                    Size::new(px(240.0), px(90.0)),
                ),
            },
        );
    }
    assert_eq!(diagram_with_notes.notes.len(), NUM_NOTES);

    // 2. introspection_plan_refresh_500_small_diff
    let t0 = Instant::now();
    let plan = plan_refresh(black_box(RefreshInput {
        source: materialized.source_id,
        dialect: Dialect::Postgres,
        baseline: &baseline,
        current: &fresh,
        diagram: &diagram_with_notes,
        policy: RefreshPolicy {
            edits: EditPolicy::TakeSource,
        },
        renames: Vec::new(),
    }));
    let elapsed = t0.elapsed();
    let plan = black_box(plan);
    assert_eq!(plan.removals.len(), 5);
    assert!(
        plan.updates.len() >= 10,
        "expected >= 10 updates (5 added cols + 5 altered cols), got {}",
        plan.updates.len()
    );
    report_bench(
        "introspection_plan_refresh_500_small_diff",
        elapsed,
        &format!(
            "unchanged={} updates={} removals={} additions={} conflicts={}",
            plan.unchanged,
            plan.updates.len(),
            plan.removals.len(),
            plan.additions.len(),
            plan.conflicts.len()
        ),
    );

    // 3. introspection_apply_refresh_500
    let selection = RefreshSelection::accept_all();
    let t0 = Instant::now();
    let applied = apply_refresh_plan(
        black_box(&diagram_with_notes),
        black_box(&fresh),
        black_box(&plan),
        black_box(&selection),
    );
    let elapsed = t0.elapsed();
    let applied = black_box(applied);
    let apply_errors: Vec<_> = applied
        .validation
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .collect();
    assert!(
        apply_errors.is_empty(),
        "refreshed diagram failed validation: {:?}",
        &apply_errors[..apply_errors.len().min(5)]
    );
    assert_eq!(applied.diagram.entities.len(), NUM_TABLES - 5);
    report_bench(
        "introspection_apply_refresh_500",
        elapsed,
        &format!(
            "entities={} updated={} removed={} notes={}",
            applied.diagram.entities.len(),
            applied.updated_count,
            applied.removed_count,
            applied.diagram.notes.len()
        ),
    );
}
