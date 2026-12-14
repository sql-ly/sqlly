//! Three-way refresh merge scenarios (Spec §8 "Refresh and merge").

use std::collections::BTreeMap;

use sqlly_diagram_introspection::{
    AddedKind, CatalogRef, ConflictKind, ConflictResolution, EditPolicy, ImportedColumn,
    ImportedConstraint, ImportedConstraintKind, ImportedIndex, ImportedIndexKey, ImportedReference,
    ImportedTable, ImportedView, MetadataCoverage, MoveKind, RefreshInput, RefreshPlan,
    RefreshPolicy, RemovalTarget, RenameMapping, UpdateField, plan_refresh,
};
use sqlly_diagram_model::{
    Cardinality, Column, ColumnId, Constraint, ConstraintKind, Diagram, DiagramId, Dialect,
    EnforcementMeta, Entity, EntityId, EntityKind, Note, NoteAnchor, NoteId, NoteStyle, Point,
    Provenance, Rect, Relationship, RelationshipId, RelationshipKind, Schema, SchemaId, Size,
    SourceDescriptor, SourceId, SourceIdentity,
};

// ---------------------------------------------------------------------------
// Fixture builders
// ---------------------------------------------------------------------------

/// Deterministic UUID from a counter — readable tests, stable IDs.
fn uuid(seed: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(seed)
}

const SOURCE_SEED: u128 = 0xA000;

fn source_id() -> SourceId {
    SourceId::new(uuid(SOURCE_SEED))
}

fn qualified(schema: Option<&str>, name: &str) -> String {
    match schema {
        Some(schema) => format!("{schema}.{name}"),
        None => name.to_owned(),
    }
}

fn column(name: &str, ordinal: u32, normalized: &str, raw: &str) -> ImportedColumn {
    ImportedColumn {
        name: name.to_owned(),
        ordinal,
        normalized_type: normalized.to_owned(),
        raw_type: raw.to_owned(),
        length: None,
        precision: None,
        scale: None,
        nullable: true,
        default: None,
        generation: None,
        collation: None,
        comment: None,
        source_line: None,
    }
}

fn provenance(
    schema: Option<&str>,
    name: &str,
    seed: u64,
) -> sqlly_diagram_introspection::SourceProvenance {
    sqlly_diagram_introspection::SourceProvenance {
        provider_id: Some(format!("pg-{seed}")),
        qualified_name: qualified(schema, name),
        fingerprint: [seed as u8; 32],
        source_line: None,
    }
}

fn table(schema: &str, name: &str, columns: Vec<ImportedColumn>, seed: u64) -> ImportedTable {
    ImportedTable {
        schema: Some(schema.to_owned()),
        name: name.to_owned(),
        provenance: provenance(Some(schema), name, seed),
        columns,
        constraints: Vec::new(),
        indexes: Vec::new(),
        comment: None,
        coverage: MetadataCoverage::Complete,
    }
}

fn view(schema: &str, name: &str, dependencies: &[&str], seed: u64) -> ImportedView {
    ImportedView {
        schema: Some(schema.to_owned()),
        name: name.to_owned(),
        materialized: false,
        definition: Some("SELECT 1".to_owned()),
        columns: vec![column("id", 1, "integer", "int4")],
        dependencies: dependencies.iter().map(|d| d.to_string()).collect(),
        comment: None,
        provenance: provenance(Some(schema), name, seed),
        coverage: MetadataCoverage::Complete,
    }
}

fn catalog() -> CatalogRef {
    CatalogRef::new(Dialect::Postgres, "shop")
}

fn result_with(
    tables: Vec<ImportedTable>,
    views: Vec<ImportedView>,
) -> sqlly_diagram_introspection::ImportResult {
    sqlly_diagram_introspection::ImportResult::new(
        catalog(),
        tables,
        views,
        Vec::new(),
        Vec::new(),
        Default::default(),
    )
}

/// A diagram entity imported from the source, with columns matching
/// `columns` (name, normalized type, raw type) and the given source
/// identity.
fn imported_entity(
    diagram: &mut Diagram,
    schema_id: SchemaId,
    name: &str,
    columns: &[(&str, &str, &str)],
    definition: Option<&str>,
    identity: SourceIdentity,
    seed: u128,
) -> EntityId {
    let entity_id = EntityId::new(uuid(seed));
    let mut column_data = BTreeMap::new();
    let mut column_ids = Vec::new();
    for (index, (column_name, normalized, raw)) in columns.iter().enumerate() {
        let column_id = ColumnId::new(uuid(seed * 100 + index as u128 + 1));
        column_ids.push(column_id);
        column_data.insert(
            column_id,
            Column {
                id: column_id,
                name: column_name.to_string(),
                ordinal: index as u32 + 1,
                normalized_type: normalized.to_string(),
                raw_type: raw.to_string(),
                length: None,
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
    diagram.entities.insert(
        entity_id,
        Entity {
            id: entity_id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: name.to_owned(),
            columns: column_ids,
            column_data,
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: definition.map(std::string::ToString::to_string),
            source_identity: Some(identity),
        },
    );
    entity_id
}

fn identity(qualified_name: &str, seed: u64) -> SourceIdentity {
    SourceIdentity {
        source: source_id(),
        qualified_name: qualified_name.to_owned(),
        object_ref: None,
        fingerprint: [seed as u8; 32],
    }
}

fn diagram_with(entities: impl FnOnce(&mut Diagram)) -> Diagram {
    let mut diagram = Diagram::new(DiagramId::new(uuid(1)), "test", Dialect::Postgres);
    diagram.sources.insert(
        source_id(),
        SourceDescriptor {
            engine: "postgres".to_owned(),
            catalog: "shop".to_owned(),
            connection_ref: None,
            snapshot_fingerprint: [7u8; 32],
            capabilities: sqlly_diagram_model::SourceCapabilities::default(),
        },
    );
    let schema_id = SchemaId::new(uuid(2));
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: Some(source_id()),
            name: "public".to_owned(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::CaseSensitive,
        },
    );
    entities(&mut diagram);
    diagram
}

fn schema_id_of(diagram: &Diagram) -> SchemaId {
    diagram
        .schemas
        .values()
        .next()
        .map(|schema| schema.id)
        .expect("fixture schema")
}

fn plan_for(
    baseline: &sqlly_diagram_introspection::ImportResult,
    current: &sqlly_diagram_introspection::ImportResult,
    diagram: &Diagram,
    policy: RefreshPolicy,
    renames: Vec<RenameMapping>,
) -> RefreshPlan {
    plan_refresh(RefreshInput {
        source: source_id(),
        dialect: Dialect::Postgres,
        baseline,
        current,
        diagram,
        policy,
        renames,
    })
}

fn entity_of(diagram: &Diagram, name: &str) -> EntityId {
    diagram
        .entities
        .values()
        .find(|entity| entity.name == name)
        .map(|entity| entity.id)
        .expect("fixture entity")
}

// ---------------------------------------------------------------------------
// The baseline: two tables (customers, orders) and one view in `public`.
// ---------------------------------------------------------------------------

fn baseline_customers() -> ImportedTable {
    table(
        "public",
        "customers",
        vec![
            column("id", 1, "integer", "int4"),
            column("name", 2, "character varying", "varchar"),
        ],
        11,
    )
}

fn baseline_orders() -> ImportedTable {
    table(
        "public",
        "orders",
        vec![
            column("id", 1, "integer", "int4"),
            column("customer_id", 2, "integer", "int4"),
            column("total", 3, "numeric", "numeric"),
        ],
        12,
    )
}

fn baseline_view() -> ImportedView {
    view("public", "active_customers", &["public.customers"], 13)
}

fn baseline() -> sqlly_diagram_introspection::ImportResult {
    result_with(
        vec![baseline_customers(), baseline_orders()],
        vec![baseline_view()],
    )
}

/// The diagram mirroring the baseline: all three objects imported from the
/// source, no edits.
fn pristine_diagram() -> Diagram {
    diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        imported_entity(
            diagram,
            schema,
            "customers",
            &[
                ("id", "integer", "int4"),
                ("name", "character varying", "varchar"),
            ],
            None,
            identity("public.customers", 11),
            100,
        );
        imported_entity(
            diagram,
            schema,
            "orders",
            &[
                ("id", "integer", "int4"),
                ("customer_id", "integer", "int4"),
                ("total", "numeric", "numeric"),
            ],
            None,
            identity("public.orders", 12),
            200,
        );
        imported_entity(
            diagram,
            schema,
            "active_customers",
            &[("id", "integer", "int4")],
            Some("SELECT 1"),
            identity("public.active_customers", 13),
            300,
        );
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn repeated_identical_refresh_is_a_noop() {
    let baseline = baseline();
    let current = result_with(
        vec![baseline_customers(), baseline_orders()],
        vec![baseline_view()],
    );
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert!(
        plan.is_noop(),
        "expected no-op, got {:?}",
        (
            &plan.updates,
            &plan.additions,
            &plan.removals,
            &plan.conflicts
        )
    );
    assert_eq!(plan.unchanged, 3);
    assert_eq!(plan.baseline_fingerprint, baseline.snapshot_fingerprint);
    assert_eq!(plan.current_fingerprint, current.snapshot_fingerprint);
}

#[test]
fn new_source_tables_are_additions() {
    let baseline = baseline();
    let mut current_tables = vec![baseline_customers(), baseline_orders()];
    current_tables.push(table(
        "public",
        "invoices",
        vec![column("id", 1, "integer", "int4")],
        14,
    ));
    let current = result_with(current_tables, vec![baseline_view()]);
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.additions.len(), 1);
    assert_eq!(plan.additions[0].qualified_name, "public.invoices");
    assert_eq!(plan.additions[0].kind, AddedKind::Table);
    assert_eq!(plan.additions[0].fills_placeholder, None);
}

#[test]
fn a_placeholder_that_became_a_table_fills_the_placeholder_in_place() {
    let mut baseline = baseline();
    // Baseline knows `public.invoices` only as a boundary placeholder.
    let placeholders = vec![sqlly_diagram_introspection::ImportedPlaceholder {
        schema: Some("public".to_owned()),
        name: "invoices".to_owned(),
        referenced_by: vec!["public.orders".to_owned()],
        hop: 0,
        provenance: provenance(Some("public"), "invoices", 14),
    }];
    baseline = sqlly_diagram_introspection::ImportResult::new(
        baseline.source.clone(),
        baseline.tables,
        baseline.views,
        baseline.custom_types,
        placeholders,
        baseline.diagnostics,
    );

    // The diagram imported that placeholder as an ExternalPlaceholder
    // entity.
    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let entity_id = imported_entity(
            diagram,
            schema,
            "invoices",
            &[],
            None,
            identity("public.invoices", 14),
            150,
        );
        let entity = diagram.entities.get_mut(&entity_id).unwrap();
        entity.kind = EntityKind::ExternalPlaceholder;
    });

    // Current result: the placeholder is now a real, importable table.
    let current = result_with(
        vec![
            baseline_customers(),
            baseline_orders(),
            table(
                "public",
                "invoices",
                vec![column("id", 1, "integer", "int4")],
                14,
            ),
        ],
        vec![baseline_view()],
    );

    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.additions.len(), 1);
    assert_eq!(plan.additions[0].kind, AddedKind::Table);
    let fills = plan.additions[0]
        .fills_placeholder
        .expect("should fill the placeholder");
    let placeholder = diagram.entities.get(&fills).unwrap();
    assert_eq!(placeholder.name, "invoices");
    assert_eq!(placeholder.kind, EntityKind::ExternalPlaceholder);
    // And the placeholder is not planned for deletion at the same time.
    assert!(plan.removals.is_empty());
}

#[test]
fn source_deletion_plans_a_removal_with_cascade() {
    let baseline = baseline();
    let current = result_with(vec![baseline_customers()], vec![baseline_view()]);
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.removals.len(), 1);
    assert_eq!(plan.removals[0].qualified_name, "public.orders");
    assert!(!plan.removals[0].kept_local);
    match &plan.removals[0].target {
        RemovalTarget::Entity { entity } => {
            let removed = diagram
                .entities
                .get(entity)
                .expect("planned removal names a real entity");
            assert_eq!(removed.name, "orders");
        }
        other => panic!("expected entity removal, got {other:?}"),
    }
}

#[test]
fn user_added_columns_survive_when_the_policy_keeps_local_edits() {
    let baseline = baseline();
    // The source deleted `customers` entirely.
    let current = result_with(Vec::new(), vec![baseline_view()]);

    // The user added a `vip_tier` column to the imported customers entity.
    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let entity_id = imported_entity(
            diagram,
            schema,
            "customers",
            &[
                ("id", "integer", "int4"),
                ("name", "character varying", "varchar"),
            ],
            None,
            identity("public.customers", 11),
            100,
        );
        let entity = diagram.entities.get_mut(&entity_id).unwrap();
        let vip_tier = ColumnId::new(uuid(999));
        entity.columns.push(vip_tier);
        entity.column_data.insert(
            vip_tier,
            Column {
                id: vip_tier,
                name: "vip_tier".to_owned(),
                ordinal: 3,
                normalized_type: "boolean".to_owned(),
                raw_type: "bool".to_owned(),
                length: None,
                precision: None,
                scale: None,
                nullable: true,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
        );
    });
    let customers = entity_of(&diagram, "customers");
    let vip_tier = ColumnId::new(uuid(999));

    // KeepLocalEdits: the entity survives as design-only, and the cascade
    // preview shows what the deletion *would* take — including the
    // user-added column.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy {
            edits: EditPolicy::KeepLocalEdits,
        },
        vec![],
    );
    assert_eq!(plan.removals.len(), 1);
    assert!(plan.removals[0].kept_local, "edited entity kept locally");
    let cascade = &plan.removals[0].cascade;
    let cascade_columns = cascade
        .entities
        .get(&customers)
        .expect("cascade names the entity's columns");
    assert!(
        cascade_columns.contains(&vip_tier),
        "the user-added column would go with the deletion"
    );

    // TakeSource: the deletion proceeds and the cascade takes the
    // user-added column with it.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy {
            edits: EditPolicy::TakeSource,
        },
        vec![],
    );
    assert_eq!(plan.removals.len(), 1);
    assert!(!plan.removals[0].kept_local);

    // Ask: the contested deletion becomes a conflict.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert!(plan.removals.is_empty());
    assert_eq!(plan.conflicts.len(), 1);
    assert_eq!(plan.conflicts[0].kind, ConflictKind::SourceDeleted);
    assert_eq!(plan.conflicts[0].resolution, ConflictResolution::Pending);
}

#[test]
fn a_note_anchored_to_a_column_counts_as_a_local_edit() {
    let baseline = baseline();
    let current = result_with(
        vec![baseline_customers(), {
            // orders loses `total` at the source.
            let mut orders = baseline_orders();
            orders.columns.pop();
            orders
        }],
        vec![baseline_view()],
    );

    // ...but the user pinned a note to that column.
    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let orders = imported_entity(
            diagram,
            schema,
            "orders",
            &[
                ("id", "integer", "int4"),
                ("customer_id", "integer", "int4"),
                ("total", "numeric", "numeric"),
            ],
            None,
            identity("public.orders", 12),
            200,
        );
        let total = ColumnId::new(uuid(200 * 100 + 3));
        diagram.notes.insert(
            NoteId::new(uuid(700)),
            Note {
                id: NoteId::new(uuid(700)),
                text: "shipping total".to_owned(),
                anchor: Some(NoteAnchor::Column(orders, total)),
                style: NoteStyle::default(),
                rect: Rect {
                    origin: Point {
                        x: sqlly_diagram_model::LogicalPx(0),
                        y: sqlly_diagram_model::LogicalPx(0),
                    },
                    size: Size {
                        w: sqlly_diagram_model::LogicalPx(10),
                        h: sqlly_diagram_model::LogicalPx(10),
                    },
                },
            },
        );
    });

    // Ask: the contested column deletion is a conflict, not a removal.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert!(plan.removals.is_empty());
    assert!(
        plan.conflicts
            .iter()
            .any(|conflict| conflict.kind == ConflictKind::SourceDeleted
                && conflict.detail.contains("total"))
    );

    // KeepLocalEdits: the column (and its note) survive.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy {
            edits: EditPolicy::KeepLocalEdits,
        },
        vec![],
    );
    assert!(plan.removals.iter().any(|removal| removal.kept_local
        && matches!(&removal.target, RemovalTarget::Column { name, .. } if name == "total")));
}

#[test]
fn column_deleted_at_source_plans_a_column_removal_with_cascade() {
    let baseline = baseline();
    // orders loses its `total` column at the source.
    let mut current_orders = baseline_orders();
    current_orders.columns.pop(); // drop `total`
    let current = result_with(
        vec![baseline_customers(), current_orders],
        vec![baseline_view()],
    );
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.removals.len(), 1);
    match &plan.removals[0].target {
        RemovalTarget::Column { name, entity, .. } => {
            assert_eq!(name, "total");
            assert_eq!(diagram.entities.get(entity).unwrap().name, "orders");
        }
        other => panic!("expected column removal, got {other:?}"),
    }
}

#[test]
fn renames_only_come_from_explicit_mappings() {
    let baseline = baseline();
    // `customers` became `clients` at the source.
    let mut renamed = baseline_customers();
    renamed.name = "clients".to_owned();
    renamed.provenance = provenance(Some("public"), "clients", 15);
    let current = result_with(vec![renamed, baseline_orders()], vec![baseline_view()]);
    let diagram = pristine_diagram();

    // Without a mapping: plain removal + addition, no rename invented.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.renames.len(), 0);
    assert_eq!(plan.additions.len(), 1);
    assert_eq!(plan.additions[0].qualified_name, "public.clients");
    assert_eq!(plan.removals.len(), 1);
    assert_eq!(plan.removals[0].qualified_name, "public.customers");

    // With the explicit mapping: one rename, no add/remove.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![RenameMapping {
            from: "public.customers".to_owned(),
            to: "public.clients".to_owned(),
        }],
    );
    assert_eq!(plan.renames.len(), 1);
    assert_eq!(plan.renames[0].old_qualified_name, "public.customers");
    assert_eq!(plan.renames[0].new_qualified_name, "public.clients");
    assert_eq!(plan.renames[0].entity, entity_of(&diagram, "customers"));
    assert!(plan.additions.is_empty());
    assert!(plan.removals.is_empty());
    assert!(
        plan.diagnostics
            .entries
            .iter()
            .all(|entry| entry.code != "refresh-mapping-unused")
    );
}

#[test]
fn a_mapping_that_matches_nothing_is_reported() {
    let import = baseline();
    let diagram = pristine_diagram();
    let plan = plan_for(
        &import,
        &import,
        &diagram,
        RefreshPolicy::default(),
        vec![RenameMapping {
            from: "public.nope".to_owned(),
            to: "public.also_nope".to_owned(),
        }],
    );
    assert!(
        plan.diagnostics
            .entries
            .iter()
            .any(|entry| entry.code == "refresh-mapping-unused")
    );
}

#[test]
fn source_changed_unedited_fields_become_updates() {
    let baseline = baseline();
    let mut changed_customers = baseline_customers();
    changed_customers.columns[1].nullable = false;
    changed_customers.columns[1].normalized_type = "text".to_owned();
    changed_customers.columns[1].raw_type = "text".to_owned();
    let current = result_with(
        vec![changed_customers, baseline_orders()],
        vec![baseline_view()],
    );
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.conflicts.len(), 0);
    let fields: Vec<UpdateField> = plan
        .updates
        .iter()
        .filter(|update| update.column.as_deref() == Some("name"))
        .map(|update| update.field)
        .collect();
    assert!(fields.contains(&UpdateField::ColumnNullable));
    assert!(fields.contains(&UpdateField::ColumnType));
    assert!(fields.contains(&UpdateField::ColumnRawType));
}

#[test]
fn field_changed_on_both_sides_conflicts_per_policy() {
    let baseline = baseline();
    // Source: `name` became non-null text.
    let mut source_changed = baseline_customers();
    source_changed.columns[1].nullable = false;
    source_changed.columns[1].normalized_type = "text".to_owned();
    let current = result_with(
        vec![source_changed, baseline_orders()],
        vec![baseline_view()],
    );

    // The user locally changed `name`'s type too (but not nullability).
    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let entity_id = imported_entity(
            diagram,
            schema,
            "customers",
            &[
                ("id", "integer", "int4"),
                ("name", "character varying", "varchar"),
            ],
            None,
            identity("public.customers", 11),
            100,
        );
        let entity = diagram.entities.get_mut(&entity_id).unwrap();
        for column in entity.column_data.values_mut() {
            if column.name == "name" {
                column.normalized_type = "character varying (40)".to_owned();
                column.raw_type = "varchar(40)".to_owned();
            }
        }
    });

    // Ask: conflict, no type update; nullability is not locally edited so
    // its update is non-conflicting and planned anyway.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    let type_conflicts = plan
        .conflicts
        .iter()
        .filter(|conflict| conflict.kind == ConflictKind::SourceAndLocalChanged)
        .count();
    assert_eq!(type_conflicts, 1);
    assert_eq!(plan.conflicts[0].resolution, ConflictResolution::Pending);
    assert!(
        plan.updates
            .iter()
            .any(|update| update.field == UpdateField::ColumnNullable)
    );
    assert!(
        !plan
            .updates
            .iter()
            .any(|update| update.field == UpdateField::ColumnType)
    );

    // KeepLocalEdits: conflict records the local win; no type update.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy {
            edits: EditPolicy::KeepLocalEdits,
        },
        vec![],
    );
    assert!(plan.conflicts.iter().any(|conflict| {
        conflict.kind == ConflictKind::SourceAndLocalChanged
            && conflict.resolution == ConflictResolution::KeepLocal
    }));
    assert!(
        !plan
            .updates
            .iter()
            .any(|update| update.field == UpdateField::ColumnType)
    );

    // TakeSource: the update is planned and the conflict records the
    // override.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy {
            edits: EditPolicy::TakeSource,
        },
        vec![],
    );
    assert!(
        plan.updates
            .iter()
            .any(|update| update.field == UpdateField::ColumnType)
    );
    assert!(plan.conflicts.iter().any(|conflict| {
        conflict.kind == ConflictKind::SourceAndLocalChanged
            && conflict.resolution == ConflictResolution::TakeSource
    }));
}

#[test]
fn schema_moves_and_column_reorders_become_moves() {
    let baseline = baseline();
    // Source moved orders to `archive` and swapped two column ordinals.
    let mut moved_orders = baseline_orders();
    moved_orders.schema = Some("archive".to_owned());
    moved_orders.provenance = provenance(Some("archive"), "orders", 12);
    moved_orders.columns[1].ordinal = 3;
    moved_orders.columns[2].ordinal = 2;
    let current = result_with(
        vec![baseline_customers(), moved_orders],
        vec![baseline_view()],
    );
    let diagram = pristine_diagram();

    // Without a mapping, the schema move is an identity change: plain
    // removal + addition (identity is the qualified name).
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(plan.additions.len(), 1);
    assert_eq!(plan.additions[0].qualified_name, "archive.orders");
    assert_eq!(plan.removals.len(), 1);
    assert_eq!(plan.removals[0].qualified_name, "public.orders");

    // With the explicit mapping, the same drift becomes a Move.
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![RenameMapping {
            from: "public.orders".to_owned(),
            to: "archive.orders".to_owned(),
        }],
    );
    assert!(plan.additions.is_empty() && plan.removals.is_empty());
    let schema_moves = plan
        .moves
        .iter()
        .filter(|movement| matches!(movement.kind, MoveKind::Schema { .. }))
        .count();
    assert_eq!(schema_moves, 1);
    let reorders: Vec<_> = plan
        .moves
        .iter()
        .filter_map(|movement| match &movement.kind {
            MoveKind::ColumnReorder { column, from, to } => Some((column.as_str(), *from, *to)),
            _ => None,
        })
        .collect();
    assert_eq!(reorders.len(), 2); // both columns changed position
    assert!(reorders.contains(&("customer_id", 2, 3)));
    assert!(reorders.contains(&("total", 3, 2)));
}

#[test]
fn view_dependency_changes_become_updates() {
    let baseline = baseline();
    let mut changed_view = baseline_view();
    changed_view.dependencies.push("public.invoices".to_owned());
    let current = result_with(
        vec![baseline_customers(), baseline_orders()],
        vec![changed_view],
    );
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert!(
        plan.updates
            .iter()
            .any(|update| update.field == UpdateField::ViewDependencies)
    );
}

#[test]
fn user_created_entities_are_never_removed_and_collisions_surface() {
    let baseline = baseline();
    // Source gains `wishlist`; the diagram already has a user-created
    // entity with that bare name.
    let mut current_tables = vec![baseline_customers(), baseline_orders()];
    current_tables.push(table(
        "public",
        "wishlist",
        vec![column("id", 1, "integer", "int4")],
        16,
    ));
    let current = result_with(current_tables, vec![baseline_view()]);

    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let entity_id = EntityId::new(uuid(400));
        diagram.entities.insert(
            entity_id,
            Entity {
                id: entity_id,
                schema,
                kind: EntityKind::Table,
                name: "wishlist".to_owned(),
                columns: Vec::new(),
                column_data: BTreeMap::new(),
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None, // user-created, design-only
            },
        );
    });

    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    // The addition is planned (the caller resolves schema-level overlap),
    // and the collision surfaces as a conflict naming the design-only
    // entity.
    assert!(
        plan.additions
            .iter()
            .any(|addition| addition.qualified_name == "public.wishlist")
    );
    assert!(plan.conflicts.iter().any(|conflict| {
        conflict.kind == ConflictKind::NameCollision
            && conflict.entity == Some(entity_of(&diagram, "wishlist"))
    }));
    // And the design-only entity is nowhere in the removals.
    assert!(plan.removals.is_empty());
}

#[test]
fn user_drawn_relationships_count_as_local_edits() {
    let baseline = baseline();
    let current = result_with(vec![baseline_customers()], vec![baseline_view()]);
    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let customers = imported_entity(
            diagram,
            schema,
            "customers",
            &[
                ("id", "integer", "int4"),
                ("name", "character varying", "varchar"),
            ],
            None,
            identity("public.customers", 11),
            100,
        );
        let orders = imported_entity(
            diagram,
            schema,
            "orders",
            &[
                ("id", "integer", "int4"),
                ("customer_id", "integer", "int4"),
                ("total", "numeric", "numeric"),
            ],
            None,
            identity("public.orders", 12),
            200,
        );
        let relationship_id = RelationshipId::new(uuid(500));
        diagram.relationships.insert(
            relationship_id,
            Relationship {
                id: relationship_id,
                source_entity: orders,
                target_entity: customers,
                column_pairs: Vec::new(),
                kind: RelationshipKind::Logical,
                cardinality: Cardinality::OneToMany,
                on_delete: None,
                on_update: None,
                provenance: Provenance::UserCreated,
                constraint_name: None,
            },
        );
    });
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy {
            edits: EditPolicy::KeepLocalEdits,
        },
        vec![],
    );
    // orders has a user-drawn relationship → local edits → kept local.
    assert!(
        plan.removals
            .iter()
            .any(|removal| removal.qualified_name == "public.orders" && removal.kept_local)
    );
}

#[test]
fn imported_foreign_keys_do_not_count_as_local_edits() {
    // Baseline orders carries an imported FK to customers; the diagram
    // mirrors it; nothing changed anywhere — the refresh must be a no-op.
    let mut baseline_orders = baseline_orders();
    baseline_orders.constraints.push(ImportedConstraint {
        name: Some("orders_customer_id_fkey".to_owned()),
        kind: ImportedConstraintKind::ForeignKey,
        columns: vec!["customer_id".to_owned()],
        references: Some(ImportedReference {
            table: "public.customers".to_owned(),
            columns: vec!["id".to_owned()],
        }),
        expression: None,
        on_delete: None,
        on_update: None,
        enforcement: EnforcementMeta::default(),
        source_line: None,
    });
    let mut orders_index = ImportedIndex {
        name: "orders_pkey".to_owned(),
        primary: true,
        method: Some("btree".to_owned()),
        keys: vec![ImportedIndexKey {
            column: Some("id".to_owned()),
            direction: None,
            expression: None,
        }],
        includes: Vec::new(),
        predicate: None,
        unique: true,
        vendor_properties: BTreeMap::new(),
        source_line: None,
    };
    orders_index.primary = true;
    baseline_orders.indexes.push(orders_index);

    let baseline = result_with(
        vec![baseline_customers(), baseline_orders.clone()],
        vec![baseline_view()],
    );
    let current = result_with(
        vec![baseline_customers(), baseline_orders],
        vec![baseline_view()],
    );

    let diagram = diagram_with(|diagram| {
        let schema = schema_id_of(diagram);
        let customers = imported_entity(
            diagram,
            schema,
            "customers",
            &[
                ("id", "integer", "int4"),
                ("name", "character varying", "varchar"),
            ],
            None,
            identity("public.customers", 11),
            100,
        );
        let orders = imported_entity(
            diagram,
            schema,
            "orders",
            &[
                ("id", "integer", "int4"),
                ("customer_id", "integer", "int4"),
                ("total", "numeric", "numeric"),
            ],
            None,
            identity("public.orders", 12),
            200,
        );
        // Columns of orders: uuid(20001)=id, uuid(20002)=customer_id,
        // uuid(20003)=total. Customers: uuid(10001)=id.
        let customer_id_column = ColumnId::new(uuid(20002));
        let constraint_id = sqlly_diagram_model::ConstraintId::new(uuid(600));
        let entity = diagram.entities.get_mut(&orders).unwrap();
        entity.constraints.insert(
            constraint_id,
            Constraint {
                id: constraint_id,
                kind: ConstraintKind::ForeignKey {
                    ref_entity: customers,
                    ref_columns: vec![ColumnId::new(uuid(10001))],
                    on_delete: None,
                    on_update: None,
                },
                columns: vec![customer_id_column],
                name: Some("orders_customer_id_fkey".to_owned()),
                expression: None,
                enforcement: EnforcementMeta::default(),
            },
        );
        let index_id = sqlly_diagram_model::IndexId::new(uuid(601));
        let id_column = ColumnId::new(uuid(20001));
        entity.indexes.insert(
            index_id,
            sqlly_diagram_model::Index {
                id: index_id,
                name: "orders_pkey".to_owned(),
                method: Some("btree".to_owned()),
                keys: vec![sqlly_diagram_model::IndexKey {
                    column: Some(id_column),
                    direction: None,
                    expression: None,
                }],
                includes: Vec::new(),
                predicate: None,
                unique: true,
                vendor_properties: BTreeMap::new(),
            },
        );
    });
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert!(
        plan.is_noop(),
        "imported FK constraints and indexes are not local edits: {:?}",
        plan.conflicts
    );
}

#[test]
fn refresh_is_deterministic_regardless_of_input_order() {
    let baseline = baseline();
    let mut changed = baseline_customers();
    changed.columns[1].nullable = false;
    let current_sorted = result_with(
        vec![changed.clone(), baseline_orders()],
        vec![baseline_view()],
    );
    let current_shuffled = result_with(vec![baseline_orders(), changed], vec![baseline_view()]);
    let diagram = pristine_diagram();

    let one = plan_for(
        &baseline,
        &current_sorted,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    let two = plan_for(
        &baseline,
        &current_shuffled,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(one, two, "same inputs in different vector order");
    // And running it twice on identical input reproduces byte-identical
    // plans.
    let three = plan_for(
        &baseline,
        &current_sorted,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    assert_eq!(one, three);
}

#[test]
fn a_catalog_mismatch_produces_an_error_diagnostic_and_no_plan() {
    let baseline = baseline();
    let current = sqlly_diagram_introspection::ImportResult::new(
        CatalogRef::new(Dialect::MySql, "other"),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Default::default(),
    );
    let diagram = pristine_diagram();
    let plan = plan_for(
        &baseline,
        &current,
        &diagram,
        RefreshPolicy::default(),
        vec![],
    );
    // No actions are planned — only the error diagnostic.
    assert!(plan.additions.is_empty() && plan.removals.is_empty() && plan.updates.is_empty());
    assert!(
        plan.diagnostics
            .entries
            .iter()
            .any(|entry| entry.code == "refresh-source-mismatch")
    );
}
