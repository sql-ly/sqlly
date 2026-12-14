//! Seven-engine fixture integration tests covering scopes, boundary policies,
//! dialect semantics, deterministic materialization, validation, and refresh.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_diagram_introspection::{
    BoundaryPolicy, BoundaryReference, CatalogRef, DiagramFeature, ImportDiagnostics,
    ImportRequest, ImportResult, ImportScope, ImportedColumn, ImportedConstraint,
    ImportedConstraintKind, ImportedCustomType, ImportedIndex, ImportedIndexKey, ImportedReference,
    ImportedTable, ImportedView, MetadataCoverage, QualifiedEntityRef, ReferenceDecision,
    RefreshInput, RefreshPolicy, SchemaRef, SourceProvenance, boundary_diagnostics, capabilities,
    fingerprint_value, materialize_diagram, placeholder_for, plan_refresh, qualified_name,
    resolve_references,
};
use sqlly_diagram_model::{
    Area, AreaId, Column, ColumnId, ConstraintKind, CustomTypeKind, DiagramId, Dialect,
    EnforcementMeta, Entity, EntityId, EntityKind, LogicalPx, Note, NoteAnchor, NoteId, NoteStyle,
    Point, Rect, ReferentialAction, RelationshipKind, Rgba8, Size, SortDirection, canonical_hash,
};
use uuid::Uuid;

// ---------------------------------------------------------------------------
// Fixture helpers
// ---------------------------------------------------------------------------

fn col(name: &str, ordinal: u32, normalized: &str, raw: &str, nullable: bool) -> ImportedColumn {
    ImportedColumn {
        name: name.to_owned(),
        ordinal,
        normalized_type: normalized.to_owned(),
        raw_type: raw.to_owned(),
        length: None,
        precision: None,
        scale: None,
        nullable,
        default: None,
        generation: None,
        collation: None,
        comment: None,
        source_line: None,
    }
}

fn pk(name: Option<&str>, columns: &[&str]) -> ImportedConstraint {
    ImportedConstraint {
        name: name.map(str::to_owned),
        kind: ImportedConstraintKind::PrimaryKey,
        columns: columns.iter().map(|c| (*c).to_owned()).collect(),
        references: None,
        expression: None,
        on_delete: None,
        on_update: None,
        enforcement: EnforcementMeta::default(),
        source_line: None,
    }
}

fn fk(
    name: Option<&str>,
    columns: &[&str],
    target_table: &str,
    target_columns: &[&str],
    on_delete: Option<ReferentialAction>,
    on_update: Option<ReferentialAction>,
) -> ImportedConstraint {
    ImportedConstraint {
        name: name.map(str::to_owned),
        kind: ImportedConstraintKind::ForeignKey,
        columns: columns.iter().map(|c| (*c).to_owned()).collect(),
        references: Some(ImportedReference {
            table: target_table.to_owned(),
            columns: target_columns.iter().map(|c| (*c).to_owned()).collect(),
        }),
        expression: None,
        on_delete,
        on_update,
        enforcement: EnforcementMeta::default(),
        source_line: None,
    }
}

fn check(name: &str, expression: &str, enforcement: EnforcementMeta) -> ImportedConstraint {
    ImportedConstraint {
        name: Some(name.to_owned()),
        kind: ImportedConstraintKind::Check,
        columns: Vec::new(),
        references: None,
        expression: Some(expression.to_owned()),
        on_delete: None,
        on_update: None,
        enforcement,
        source_line: None,
    }
}

fn make_table(
    schema: Option<&str>,
    name: &str,
    provider_id: Option<&str>,
    columns: Vec<ImportedColumn>,
    constraints: Vec<ImportedConstraint>,
    indexes: Vec<ImportedIndex>,
) -> ImportedTable {
    let qname = qualified_name(schema, name);
    let fp = fingerprint_value(&(&qname, &columns, &constraints, &indexes));
    ImportedTable {
        schema: schema.map(str::to_owned),
        name: name.to_owned(),
        provenance: SourceProvenance {
            provider_id: provider_id.map(str::to_owned),
            qualified_name: qname,
            fingerprint: fp,
            source_line: None,
        },
        columns,
        constraints,
        indexes,
        comment: None,
        coverage: MetadataCoverage::Complete,
    }
}

fn make_view(
    schema: Option<&str>,
    name: &str,
    materialized: bool,
    definition: &str,
    columns: Vec<ImportedColumn>,
    dependencies: &[&str],
    provider_id: Option<&str>,
) -> ImportedView {
    let qname = qualified_name(schema, name);
    let deps: Vec<String> = dependencies.iter().map(|d| (*d).to_owned()).collect();
    let fp = fingerprint_value(&(&qname, materialized, definition, &columns, &deps));
    ImportedView {
        schema: schema.map(str::to_owned),
        name: name.to_owned(),
        materialized,
        definition: Some(definition.to_owned()),
        columns,
        dependencies: deps,
        comment: None,
        provenance: SourceProvenance {
            provider_id: provider_id.map(str::to_owned),
            qualified_name: qname,
            fingerprint: fp,
            source_line: None,
        },
        coverage: MetadataCoverage::Complete,
    }
}

fn make_custom_type(
    schema: Option<&str>,
    name: &str,
    kind: CustomTypeKind,
    definition: &str,
    dependencies: &[&str],
    provider_id: Option<&str>,
) -> ImportedCustomType {
    let qname = qualified_name(schema, name);
    let deps: Vec<String> = dependencies.iter().map(|d| (*d).to_owned()).collect();
    let fp = fingerprint_value(&(&qname, kind, definition, &deps));
    ImportedCustomType {
        schema: schema.map(str::to_owned),
        name: name.to_owned(),
        kind,
        definition: Some(definition.to_owned()),
        dependencies: deps,
        provenance: SourceProvenance {
            provider_id: provider_id.map(str::to_owned),
            qualified_name: qname,
            fingerprint: fp,
            source_line: None,
        },
    }
}

// ---------------------------------------------------------------------------
// Realistic 7-engine catalog fixtures
// ---------------------------------------------------------------------------

fn sql_server_fixture() -> ImportResult {
    let source = CatalogRef::new(Dialect::SqlServer, "CommerceDb")
        .with_connection_ref(Some("conn-mssql".into()));

    let customers = make_table(
        Some("dbo"),
        "Customers",
        Some("1001"),
        vec![
            col("TenantId", 1, "int", "int", false),
            col("Id", 2, "int", "int", false),
            col("Email", 3, "EmailAddress", "dbo.EmailAddress", false),
        ],
        vec![pk(Some("PK_Customers"), &["TenantId", "Id"])],
        vec![ImportedIndex {
            name: "IX_Customers_Email".into(),
            primary: false,
            method: Some("NONCLUSTERED".into()),
            keys: vec![ImportedIndexKey {
                column: Some("Email".into()),
                direction: Some(SortDirection::Asc),
                expression: None,
            }],
            includes: vec!["Id".into()],
            predicate: Some("Email IS NOT NULL".into()),
            unique: true,
            vendor_properties: BTreeMap::new(),
            source_line: None,
        }],
    );

    let orders = make_table(
        Some("sales"),
        "Orders",
        Some("1002"),
        vec![
            col("TenantId", 1, "int", "int", false),
            col("OrderId", 2, "int", "int", false),
            col("CustomerId", 3, "int", "int", false),
            col("Total", 4, "decimal", "decimal(12,2)", false),
        ],
        vec![
            pk(Some("PK_Orders"), &["TenantId", "OrderId"]),
            fk(
                Some("FK_Orders_Customers"),
                &["TenantId", "CustomerId"],
                "dbo.Customers",
                &["TenantId", "Id"],
                Some(ReferentialAction::Cascade),
                Some(ReferentialAction::NoAction),
            ),
        ],
        Vec::new(),
    );

    let view = make_view(
        Some("sales"),
        "CustomerOrderSummary",
        false,
        "SELECT o.TenantId, o.CustomerId, o.Total FROM sales.Orders o JOIN dbo.Customers c ON o.TenantId = c.TenantId AND o.CustomerId = c.Id",
        vec![
            col("TenantId", 1, "int", "int", false),
            col("CustomerId", 2, "int", "int", false),
            col("Total", 3, "decimal", "decimal(12,2)", false),
        ],
        &["sales.Orders", "dbo.Customers"],
        Some("1003"),
    );

    let email_alias = make_custom_type(
        Some("dbo"),
        "EmailAddress",
        CustomTypeKind::Domain,
        "nvarchar(320) NOT NULL",
        &[],
        Some("257"),
    );

    ImportResult::new(
        source,
        vec![customers, orders],
        vec![view],
        vec![email_alias],
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn postgres_fixture() -> ImportResult {
    let source =
        CatalogRef::new(Dialect::Postgres, "shop_pg").with_connection_ref(Some("conn-pg".into()));

    // Quoted/case-sensitive table & column identifiers alongside snake_case.
    let accounts = make_table(
        Some("public"),
        "Accounts",
        Some("16384"),
        vec![
            col("TenantKey", 1, "uuid", "uuid", false),
            col("AccountId", 2, "bigint", "int8", false),
            col("email", 3, "text", "text", false),
        ],
        vec![pk(Some("Accounts_pkey"), &["TenantKey", "AccountId"])],
        vec![ImportedIndex {
            name: "idx_accounts_lower_email".into(),
            primary: false,
            method: Some("btree".into()),
            keys: vec![ImportedIndexKey {
                column: None,
                direction: Some(SortDirection::Asc),
                expression: Some("lower(email)".into()),
            }],
            includes: Vec::new(),
            predicate: None,
            unique: true,
            vendor_properties: BTreeMap::new(),
            source_line: None,
        }],
    );

    let orders = make_table(
        Some("public"),
        "orders",
        Some("16385"),
        vec![
            col("tenant_key", 1, "uuid", "uuid", false),
            col("id", 2, "bigint", "int8", false),
            col("account_id", 3, "bigint", "int8", false),
            col("status", 4, "order_status", "public.order_status", false),
            col("meta", 5, "order_meta", "public.order_meta", true),
        ],
        vec![
            pk(Some("orders_pkey"), &["tenant_key", "id"]),
            fk(
                Some("fk_orders_accounts"),
                &["tenant_key", "account_id"],
                "public.Accounts",
                &["TenantKey", "AccountId"],
                Some(ReferentialAction::Restrict),
                Some(ReferentialAction::Cascade),
            ),
        ],
        Vec::new(),
    );

    let mat_view = make_view(
        Some("analytics"),
        "DailyOrders",
        true,
        "SELECT tenant_key, id FROM public.orders",
        vec![
            col("tenant_key", 1, "uuid", "uuid", false),
            col("id", 2, "bigint", "int8", false),
        ],
        &["public.orders"],
        Some("16390"),
    );

    let status_enum = make_custom_type(
        Some("public"),
        "order_status",
        CustomTypeKind::Enum,
        "'draft', 'confirmed', 'shipped'",
        &[],
        Some("16391"),
    );
    let meta_composite = make_custom_type(
        Some("public"),
        "order_meta",
        CustomTypeKind::Composite,
        "(status public.order_status, note text)",
        &["public.order_status"],
        Some("16392"),
    );

    ImportResult::new(
        source,
        vec![accounts, orders],
        vec![mat_view],
        vec![status_enum, meta_composite],
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn mysql_fixture() -> ImportResult {
    let source =
        CatalogRef::new(Dialect::MySql, "shop_mysql").with_connection_ref(Some("conn-my".into()));

    let users = make_table(
        Some("shop_mysql"),
        "users",
        None,
        vec![
            col("org_id", 1, "bigint", "bigint unsigned", false),
            col("id", 2, "bigint", "bigint unsigned", false),
            col("handle", 3, "varchar", "varchar(64)", false),
        ],
        vec![pk(Some("PRIMARY"), &["org_id", "id"])],
        Vec::new(),
    );

    let sessions = make_table(
        Some("shop_mysql"),
        "sessions",
        None,
        vec![
            col("id", 1, "bigint", "bigint unsigned", false),
            col("org_id", 2, "bigint", "bigint unsigned", false),
            col("user_id", 3, "bigint", "bigint unsigned", false),
        ],
        vec![
            pk(Some("PRIMARY"), &["id"]),
            fk(
                Some("fk_sessions_users"),
                &["org_id", "user_id"],
                "shop_mysql.users",
                &["org_id", "id"],
                Some(ReferentialAction::Cascade),
                Some(ReferentialAction::Restrict),
            ),
        ],
        Vec::new(),
    );

    let view = make_view(
        Some("shop_mysql"),
        "active_sessions",
        false,
        "SELECT id, org_id, user_id FROM shop_mysql.sessions",
        vec![
            col("id", 1, "bigint", "bigint unsigned", false),
            col("org_id", 2, "bigint", "bigint unsigned", false),
            col("user_id", 3, "bigint", "bigint unsigned", false),
        ],
        &["shop_mysql.sessions"],
        None,
    );

    ImportResult::new(
        source,
        vec![users, sessions],
        vec![view],
        Vec::new(),
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn mariadb_fixture() -> ImportResult {
    let source = CatalogRef::new(Dialect::MariaDb, "inventory")
        .with_connection_ref(Some("conn-maria".into()));

    let warehouses = make_table(
        Some("inventory"),
        "warehouses",
        None,
        vec![
            col("region", 1, "varchar", "varchar(16)", false),
            col("code", 2, "varchar", "varchar(16)", false),
        ],
        vec![pk(Some("PRIMARY"), &["region", "code"])],
        Vec::new(),
    );

    let stock = make_table(
        Some("inventory"),
        "stock",
        None,
        vec![
            col("sku", 1, "varchar", "varchar(32)", false),
            col("region", 2, "varchar", "varchar(16)", false),
            col("warehouse_code", 3, "varchar", "varchar(16)", false),
            col("qty", 4, "int", "int(11)", false),
        ],
        vec![
            pk(Some("PRIMARY"), &["sku", "region", "warehouse_code"]),
            fk(
                Some("fk_stock_warehouse"),
                &["region", "warehouse_code"],
                "inventory.warehouses",
                &["region", "code"],
                Some(ReferentialAction::Restrict),
                Some(ReferentialAction::Cascade),
            ),
            check("chk_qty_nonneg", "qty >= 0", EnforcementMeta::default()),
        ],
        Vec::new(),
    );

    ImportResult::new(
        source,
        vec![warehouses, stock],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn sqlite_fixture() -> ImportResult {
    // Flat engine: schema is None on every table and view.
    let source =
        CatalogRef::new(Dialect::Sqlite, "main").with_connection_ref(Some("conn-sqlite".into()));

    let projects = make_table(
        None,
        "projects",
        Some("1"),
        vec![
            col("org_id", 1, "integer", "INTEGER", false),
            col("id", 2, "integer", "INTEGER", false),
            col("title", 3, "text", "TEXT", false),
        ],
        vec![pk(None, &["org_id", "id"])],
        Vec::new(),
    );

    let tasks = make_table(
        None,
        "tasks",
        Some("2"),
        vec![
            col("id", 1, "integer", "INTEGER", false),
            col("org_id", 2, "integer", "INTEGER", false),
            col("project_id", 3, "integer", "INTEGER", false),
            col("body", 4, "text", "TEXT", true),
        ],
        vec![
            pk(None, &["id"]),
            fk(
                None,
                &["org_id", "project_id"],
                "projects",
                &["org_id", "id"],
                Some(ReferentialAction::Cascade),
                Some(ReferentialAction::NoAction),
            ),
        ],
        Vec::new(),
    );

    let view = make_view(
        None,
        "open_tasks",
        false,
        "SELECT id, project_id FROM tasks",
        vec![
            col("id", 1, "integer", "INTEGER", false),
            col("project_id", 2, "integer", "INTEGER", false),
        ],
        &["tasks"],
        Some("3"),
    );

    ImportResult::new(
        source,
        vec![projects, tasks],
        vec![view],
        Vec::new(),
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn cockroach_fixture() -> ImportResult {
    let source = CatalogRef::new(Dialect::CockroachDb, "global_ledger")
        .with_connection_ref(Some("conn-crdb".into()));

    let ledgers = make_table(
        Some("public"),
        "Ledgers",
        Some("104"),
        vec![
            col("RegionCode", 1, "region_tier", "public.region_tier", false),
            col("LedgerId", 2, "uuid", "uuid", false),
        ],
        vec![pk(Some("Ledgers_pkey"), &["RegionCode", "LedgerId"])],
        Vec::new(),
    );

    let postings = make_table(
        Some("public"),
        "Postings",
        Some("105"),
        vec![
            col("RegionCode", 1, "region_tier", "public.region_tier", false),
            col("LedgerId", 2, "uuid", "uuid", false),
            col("PostingId", 3, "uuid", "uuid", false),
            col("AmountCents", 4, "int8", "INT8", false),
        ],
        vec![
            pk(Some("Postings_pkey"), &["RegionCode", "PostingId"]),
            fk(
                Some("fk_postings_ledgers"),
                &["RegionCode", "LedgerId"],
                "public.Ledgers",
                &["RegionCode", "LedgerId"],
                Some(ReferentialAction::Restrict),
                None,
            ),
        ],
        Vec::new(),
    );

    let tier_enum = make_custom_type(
        Some("public"),
        "region_tier",
        CustomTypeKind::Enum,
        "'us', 'eu', 'apac'",
        &[],
        Some("101"),
    );

    ImportResult::new(
        source,
        vec![ledgers, postings],
        Vec::new(),
        vec![tier_enum],
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn clickhouse_fixture() -> ImportResult {
    // Non-FK analytics engine: MergeTree tables + MaterializedView + informational constraint.
    let source = CatalogRef::new(Dialect::ClickHouse, "telemetry")
        .with_connection_ref(Some("conn-ch".into()));

    let events = make_table(
        Some("telemetry"),
        "events_raw",
        None,
        vec![
            col("event_id", 1, "uuid", "UUID", false),
            col("ts", 2, "datetime64", "DateTime64(3)", false),
            col("service", 3, "string", "LowCardinality(String)", false),
            col("latency_ms", 4, "uint32", "UInt32", false),
        ],
        vec![check(
            "chk_latency_informational",
            "latency_ms < 600000",
            EnforcementMeta {
                enforced: false,
                validated: false,
            },
        )],
        Vec::new(),
    );

    let rollup_mv = make_view(
        Some("telemetry"),
        "events_hourly_mv",
        true,
        "SELECT service, toStartOfHour(ts) AS hour FROM telemetry.events_raw",
        vec![
            col("service", 1, "string", "String", false),
            col("hour", 2, "datetime", "DateTime", false),
        ],
        &["telemetry.events_raw"],
        None,
    );

    ImportResult::new(
        source,
        vec![events],
        vec![rollup_mv],
        Vec::new(),
        Vec::new(),
        ImportDiagnostics::default(),
    )
}

fn all_engine_fixtures() -> Vec<(Dialect, ImportResult)> {
    vec![
        (Dialect::SqlServer, sql_server_fixture()),
        (Dialect::Postgres, postgres_fixture()),
        (Dialect::MySql, mysql_fixture()),
        (Dialect::MariaDb, mariadb_fixture()),
        (Dialect::Sqlite, sqlite_fixture()),
        (Dialect::CockroachDb, cockroach_fixture()),
        (Dialect::ClickHouse, clickhouse_fixture()),
    ]
}

// ---------------------------------------------------------------------------
// 1. All 7 engines: materialize -> validate clean -> refresh no-op & preserve
// ---------------------------------------------------------------------------

#[test]
fn all_seven_engines_materialize_validate_and_refresh_cleanly() {
    let fixtures = all_engine_fixtures();
    assert_eq!(fixtures.len(), Dialect::ALL.len());

    let covered: BTreeSet<Dialect> = fixtures.iter().map(|(d, _)| *d).collect();
    for dialect in Dialect::ALL {
        assert!(
            covered.contains(&dialect),
            "missing fixture for {dialect:?}"
        );
    }

    for (idx, (dialect, import)) in fixtures.into_iter().enumerate() {
        let diagram_id = DiagramId::new(Uuid::from_u128(0xE000 + idx as u128 + 1));
        let materialized = materialize_diagram(&import, diagram_id, dialect.display_name());
        let materialized_again = materialize_diagram(&import, diagram_id, dialect.display_name());

        assert!(
            materialized.validation.is_empty(),
            "{dialect:?} produced validation diagnostics: {:#?}",
            materialized.validation
        );
        assert_eq!(
            canonical_hash(&materialized.diagram),
            canonical_hash(&materialized_again.diagram),
            "{dialect:?} materialization must be deterministic"
        );

        // Identical refresh is a strict no-op.
        let noop_plan = plan_refresh(RefreshInput {
            source: materialized.source_id,
            dialect,
            baseline: &import,
            current: &import,
            diagram: &materialized.diagram,
            policy: RefreshPolicy::default(),
            renames: Vec::new(),
        });
        assert!(
            noop_plan.is_noop(),
            "{dialect:?} identical refresh was not a no-op: {noop_plan:#?}"
        );

        // Add user layout, area, note, and a local-only entity, then refresh
        // against both identical and evolved source snapshots.
        let mut edited = materialized.diagram.clone();
        let first_entity_id = *edited.entities.keys().next().expect("at least one entity");
        let first_schema_id = *edited.schemas.keys().next().expect("at least one schema");

        edited.layout.positions.insert(
            first_entity_id,
            Point::new(LogicalPx(320 * 16), LogicalPx(180 * 16)),
        );
        edited.layout.sizes.insert(
            first_entity_id,
            Size::new(LogicalPx(260 * 16), LogicalPx(140 * 16)),
        );
        edited.layout.z_order.push(first_entity_id);

        let area_id = AreaId::new(Uuid::from_u128(0xAA00 + idx as u128 + 1));
        edited.areas.insert(
            area_id,
            Area {
                id: area_id,
                parent: None,
                name: "Core Domain".into(),
                color: Rgba8::NEUTRAL,
                members: vec![first_entity_id],
                rect: Rect::new(
                    Point::new(LogicalPx(0), LogicalPx(0)),
                    Size::new(LogicalPx(640 * 16), LogicalPx(480 * 16)),
                ),
                collapsed: false,
            },
        );

        let note_id = NoteId::new(Uuid::from_u128(0xBB00 + idx as u128 + 1));
        edited.notes.insert(
            note_id,
            Note {
                id: note_id,
                text: "Reviewed architecture".into(),
                anchor: Some(NoteAnchor::Entity(first_entity_id)),
                style: NoteStyle::default(),
                rect: Rect::new(
                    Point::new(LogicalPx(40 * 16), LogicalPx(40 * 16)),
                    Size::new(LogicalPx(180 * 16), LogicalPx(80 * 16)),
                ),
            },
        );

        let local_entity_id = EntityId::new(Uuid::from_u128(0xCC00 + idx as u128 + 1));
        let local_col_id = ColumnId::new(Uuid::from_u128(0xDD00 + idx as u128 + 1));
        let mut local_col_data = BTreeMap::new();
        local_col_data.insert(
            local_col_id,
            Column {
                id: local_col_id,
                name: "scratch_id".into(),
                ordinal: 1,
                normalized_type: if dialect == Dialect::ClickHouse {
                    "uint64".into()
                } else {
                    "integer".into()
                },
                raw_type: "int".into(),
                length: None,
                precision: None,
                scale: None,
                nullable: false,
                default: None,
                generation: None,
                collation: None,
                comment: None,
            },
        );
        edited.entities.insert(
            local_entity_id,
            Entity {
                id: local_entity_id,
                schema: first_schema_id,
                kind: EntityKind::Table,
                name: "local_draft_table".into(),
                columns: vec![local_col_id],
                column_data: local_col_data,
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );

        let plan_with_local = plan_refresh(RefreshInput {
            source: materialized.source_id,
            dialect,
            baseline: &import,
            current: &import,
            diagram: &edited,
            policy: RefreshPolicy::default(),
            renames: Vec::new(),
        });
        assert!(
            plan_with_local.is_noop(),
            "{dialect:?} layout/notes/local-only entities must not break no-op refresh: {plan_with_local:#?}"
        );
        assert_eq!(plan_with_local.local_only, 1);
        assert!(plan_with_local.removals.is_empty());

        // Evolve source by adding a new table: refresh plans an Addition while
        // leaving existing IDs, layout, notes, areas, and local-only entities intact.
        let mut evolved_tables = import.tables.clone();
        let added_schema = import.tables[0].schema.as_deref();
        evolved_tables.push(make_table(
            added_schema,
            "audit_events",
            None,
            vec![col(
                "id",
                1,
                if dialect == Dialect::ClickHouse {
                    "uint64"
                } else {
                    "integer"
                },
                "int",
                false,
            )],
            Vec::new(),
            Vec::new(),
        ));
        let evolved = ImportResult::new(
            import.source.clone(),
            evolved_tables,
            import.views.clone(),
            import.custom_types.clone(),
            import.placeholders.clone(),
            ImportDiagnostics::default(),
        );

        let evolved_plan = plan_refresh(RefreshInput {
            source: materialized.source_id,
            dialect,
            baseline: &import,
            current: &evolved,
            diagram: &edited,
            policy: RefreshPolicy::default(),
            renames: Vec::new(),
        });
        assert_eq!(evolved_plan.additions.len(), 1);
        assert_eq!(evolved_plan.local_only, 1);
        assert!(evolved_plan.removals.is_empty());
        assert!(evolved_plan.conflicts.is_empty());
    }
}

// ---------------------------------------------------------------------------
// 2. Dialect-specific semantics: composite FK order, quoted IDs, ClickHouse
// ---------------------------------------------------------------------------

#[test]
fn composite_fk_column_order_is_preserved_in_constraint_and_relationship() {
    let import = sql_server_fixture();
    let materialized = materialize_diagram(
        &import,
        DiagramId::new(Uuid::from_u128(0x1111)),
        "SQL Server Composite FK",
    );
    assert!(materialized.validation.is_empty());

    let orders = materialized
        .diagram
        .entities
        .values()
        .find(|e| e.name == "Orders")
        .expect("Orders entity");
    let customers = materialized
        .diagram
        .entities
        .values()
        .find(|e| e.name == "Customers")
        .expect("Customers entity");

    let fk_rel = materialized
        .diagram
        .relationships
        .values()
        .find(|r| r.kind == RelationshipKind::ForeignKey)
        .expect("FK relationship");
    assert_eq!(fk_rel.source_entity, orders.id);
    assert_eq!(fk_rel.target_entity, customers.id);

    let pair_names: Vec<(&str, &str)> = fk_rel
        .column_pairs
        .iter()
        .map(|(src, tgt)| {
            (
                orders.column_data[src].name.as_str(),
                customers.column_data[tgt].name.as_str(),
            )
        })
        .collect();
    assert_eq!(
        pair_names,
        vec![("TenantId", "TenantId"), ("CustomerId", "Id")]
    );

    let fk_constraint = orders
        .constraints
        .values()
        .find(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }))
        .expect("FK constraint");
    if let ConstraintKind::ForeignKey { ref_columns, .. } = &fk_constraint.kind {
        let src_names: Vec<&str> = fk_constraint
            .columns
            .iter()
            .map(|id| orders.column_data[id].name.as_str())
            .collect();
        let tgt_names: Vec<&str> = ref_columns
            .iter()
            .map(|id| customers.column_data[id].name.as_str())
            .collect();
        assert_eq!(src_names, vec!["TenantId", "CustomerId"]);
        assert_eq!(tgt_names, vec!["TenantId", "Id"]);
    }
}

#[test]
fn postgres_preserves_quoted_case_sensitive_identifiers_and_custom_type_dependencies() {
    let import = postgres_fixture();
    let materialized = materialize_diagram(
        &import,
        DiagramId::new(Uuid::from_u128(0x2222)),
        "Postgres Quoted",
    );
    assert!(materialized.validation.is_empty());

    let accounts = materialized
        .diagram
        .entities
        .values()
        .find(|e| e.name == "Accounts")
        .expect("Accounts entity keeps original case");
    let col_names: Vec<&str> = accounts
        .columns
        .iter()
        .map(|id| accounts.column_data[id].name.as_str())
        .collect();
    assert_eq!(col_names, vec!["TenantKey", "AccountId", "email"]);

    let status_type = materialized
        .diagram
        .custom_types
        .values()
        .find(|t| t.name == "order_status")
        .expect("order_status enum");
    let meta_type = materialized
        .diagram
        .custom_types
        .values()
        .find(|t| t.name == "order_meta")
        .expect("order_meta composite");
    assert_eq!(meta_type.dependencies, vec![status_type.id]);

    let mv = materialized
        .diagram
        .entities
        .values()
        .find(|e| e.name == "DailyOrders")
        .expect("DailyOrders materialized view");
    assert_eq!(mv.kind, EntityKind::MaterializedView);
    assert!(
        materialized
            .diagram
            .relationships
            .values()
            .any(|r| r.kind == RelationshipKind::Dependency && r.source_entity == mv.id)
    );
}

#[test]
fn clickhouse_honors_non_fk_engine_semantics() {
    let cap = capabilities(Dialect::ClickHouse);
    assert!(!cap.drives(DiagramFeature::EnforcedForeignKeys));

    let import = clickhouse_fixture();
    let materialized = materialize_diagram(
        &import,
        DiagramId::new(Uuid::from_u128(0x3333)),
        "ClickHouse Telemetry",
    );
    assert!(materialized.validation.is_empty());

    let descriptor = &materialized.diagram.sources[&materialized.source_id];
    assert!(!descriptor.capabilities.supports_indexes);
    assert!(!descriptor.capabilities.supports_referential_actions);
    assert!(descriptor.capabilities.supports_materialized_views);

    let fk_count = materialized
        .diagram
        .relationships
        .values()
        .filter(|r| r.kind == RelationshipKind::ForeignKey)
        .count();
    let dep_count = materialized
        .diagram
        .relationships
        .values()
        .filter(|r| r.kind == RelationshipKind::Dependency)
        .count();
    assert_eq!(fk_count, 0);
    assert_eq!(dep_count, 1);

    let events = materialized
        .diagram
        .entities
        .values()
        .find(|e| e.name == "events_raw")
        .expect("events_raw");
    let chk = events
        .constraints
        .values()
        .next()
        .expect("informational check");
    assert!(!chk.enforcement.enforced);
    assert!(!chk.enforcement.validated);
}

// ---------------------------------------------------------------------------
// 3. All 3 scopes + all 4 boundary policies end-to-end
// ---------------------------------------------------------------------------

#[test]
fn all_three_scopes_validate_and_four_boundary_policies_materialize_cleanly() {
    let catalog = CatalogRef::new(Dialect::Postgres, "erp");

    // Verify all 3 scopes validate cleanly.
    let db_scope = ImportScope::Database {
        catalog: catalog.clone(),
    };
    let schema_scope = ImportScope::Schemas {
        catalog: catalog.clone(),
        schemas: vec![SchemaRef::new("sales")],
    };
    let entity_scope = ImportScope::Entities {
        entities: vec![QualifiedEntityRef::new(Some("sales".into()), "orders")],
    };
    for scope in [&db_scope, &schema_scope, &entity_scope] {
        assert!(scope.validate().is_ok());
    }

    // In-scope table: sales.orders -> billing.accounts (hop 0) -> core.tenants (hop 1)
    //                              -> billing.plans (hop 0)
    let orders = make_table(
        Some("sales"),
        "orders",
        Some("10"),
        vec![
            col("id", 1, "integer", "int4", false),
            col("account_id", 2, "integer", "int4", false),
            col("plan_id", 3, "integer", "int4", false),
        ],
        vec![
            pk(Some("orders_pkey"), &["id"]),
            fk(
                Some("fk_orders_accounts"),
                &["account_id"],
                "billing.accounts",
                &["id"],
                Some(ReferentialAction::Restrict),
                None,
            ),
            fk(
                Some("fk_orders_plans"),
                &["plan_id"],
                "billing.plans",
                &["id"],
                Some(ReferentialAction::Restrict),
                None,
            ),
        ],
        Vec::new(),
    );
    let accounts = make_table(
        Some("billing"),
        "accounts",
        Some("20"),
        vec![
            col("id", 1, "integer", "int4", false),
            col("tenant_id", 2, "integer", "int4", false),
        ],
        vec![
            pk(Some("accounts_pkey"), &["id"]),
            fk(
                Some("fk_accounts_tenants"),
                &["tenant_id"],
                "core.tenants",
                &["id"],
                Some(ReferentialAction::Restrict),
                None,
            ),
        ],
        Vec::new(),
    );
    let plans = make_table(
        Some("billing"),
        "plans",
        Some("21"),
        vec![col("id", 1, "integer", "int4", false)],
        vec![pk(Some("plans_pkey"), &["id"])],
        Vec::new(),
    );
    let tenants = make_table(
        Some("core"),
        "tenants",
        Some("30"),
        vec![col("id", 1, "integer", "int4", false)],
        vec![pk(Some("tenants_pkey"), &["id"])],
        Vec::new(),
    );

    let external_catalog: BTreeMap<String, ImportedTable> = [accounts, plans, tenants]
        .into_iter()
        .map(|t| (t.qualified_name(), t))
        .collect();

    let refs = vec![
        BoundaryReference::direct(QualifiedEntityRef::new(Some("billing".into()), "accounts")),
        BoundaryReference::direct(QualifiedEntityRef::new(Some("billing".into()), "plans")),
        BoundaryReference::through(
            QualifiedEntityRef::new(Some("core".into()), "tenants"),
            vec!["sales.orders".into(), "billing.accounts".into()],
        ),
    ];

    let run_policy = |policy: BoundaryPolicy, cap: Option<u32>| -> (ImportResult, usize, usize) {
        let mut req = ImportRequest::new(schema_scope.clone());
        req.boundary = policy;
        req.expansion_cap = cap;
        assert!(req.validate().is_ok());

        let decisions = resolve_references(&req, &refs);
        let diags = boundary_diagnostics(&req, &decisions);
        let mut tables = vec![orders.clone()];
        let mut placeholders = Vec::new();

        for (_, reference, decision) in &decisions {
            let target_qname = reference.target.qualified_name();
            match decision {
                ReferenceDecision::Expand => {
                    if let Some(tbl) = external_catalog.get(&target_qname) {
                        tables.push(tbl.clone());
                    }
                }
                ReferenceDecision::Placeholder => {
                    placeholders.push(placeholder_for(
                        reference,
                        "sales.orders",
                        fingerprint_value(&target_qname),
                    ));
                }
                ReferenceDecision::Omit => {}
            }
        }

        let result = ImportResult::new(
            catalog.clone(),
            tables,
            Vec::new(),
            Vec::new(),
            placeholders,
            diags,
        );
        let materialized =
            materialize_diagram(&result, DiagramId::new(Uuid::from_u128(0x4444)), "Boundary");
        assert!(
            materialized.validation.is_empty(),
            "policy {policy:?} (cap {cap:?}) failed validation: {:#?}",
            materialized.validation
        );
        let real_tables = materialized
            .diagram
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::Table)
            .count();
        let placeholder_entities = materialized
            .diagram
            .entities
            .values()
            .filter(|e| e.kind == EntityKind::ExternalPlaceholder)
            .count();
        (result, real_tables, placeholder_entities)
    };

    // 1. Omit: only sales.orders, zero placeholders, boundary-omitted diagnostics.
    let (omit_res, omit_tables, omit_ph) = run_policy(BoundaryPolicy::Omit, None);
    assert_eq!(omit_tables, 1);
    assert_eq!(omit_ph, 0);
    assert!(
        omit_res
            .diagnostics
            .entries
            .iter()
            .any(|d| d.code == "boundary-omitted")
    );

    // 2. Placeholder: sales.orders + 3 external placeholders.
    let (_ph_res, ph_tables, ph_count) = run_policy(BoundaryPolicy::Placeholder, None);
    assert_eq!(ph_tables, 1);
    assert_eq!(ph_count, 3);

    // 3. IncludeOneHop: expands direct hops (billing.accounts, billing.plans),
    //    downgrades depth-2 (core.tenants) to a placeholder with boundary-capped.
    let (one_hop_res, one_hop_tables, one_hop_ph) = run_policy(BoundaryPolicy::IncludeOneHop, None);
    assert_eq!(one_hop_tables, 3);
    assert_eq!(one_hop_ph, 1);
    assert!(
        one_hop_res
            .diagnostics
            .entries
            .iter()
            .any(|d| d.code == "boundary-capped")
    );

    // 4. IncludeTransitive with cap=1: expands 1 table deterministically,
    //    caps the remaining 2 into placeholders.
    let (trans_res, trans_tables, trans_ph) =
        run_policy(BoundaryPolicy::IncludeTransitive, Some(1));
    assert_eq!(trans_tables, 2);
    assert_eq!(trans_ph, 2);
    assert!(
        trans_res
            .diagnostics
            .entries
            .iter()
            .any(|d| d.code == "boundary-capped")
    );
}

// ---------------------------------------------------------------------------
// 4. Native adapter -> materialize -> validate -> refresh pipeline
// ---------------------------------------------------------------------------

#[cfg(feature = "native")]
#[test]
fn native_catalog_snapshot_end_to_end_materializes_and_refreshes_cleanly() {
    use sqlly_core::object_model::{ColumnInfo, ConstraintInfo, ObjectKind, ObjectNode};
    use sqlly_diagram_introspection::{
        NativeCatalogSnapshot, NativeCustomTypeRow, NativeForeignKeyRow, NativeTableInput,
        NativeViewRow, map_catalog_snapshot,
    };

    fn core_col(name: &str, ordinal: i32, type_name: &str) -> ColumnInfo {
        ColumnInfo {
            name: name.to_owned(),
            ordinal,
            type_name: type_name.to_owned(),
            max_length: 0,
            precision: 0,
            scale: 0,
            is_nullable: false,
            is_identity: false,
            is_computed: false,
            default_value: None,
            collation: None,
        }
    }

    let mut customers = ObjectNode::new(ObjectKind::Table, "customers".to_owned());
    customers.schema = Some("public".to_owned());
    let mut orders = ObjectNode::new(ObjectKind::Table, "orders".to_owned());
    orders.schema = Some("public".to_owned());

    let cust_cols = vec![
        core_col("tenant_id", 1, "integer"),
        core_col("id", 2, "integer"),
    ];
    let order_cols = vec![
        core_col("tenant_id", 1, "integer"),
        core_col("id", 2, "integer"),
        core_col("customer_id", 3, "integer"),
        core_col("status", 4, "order_status"),
    ];

    let cust_constraints = vec![ConstraintInfo {
        name: "customers_pkey".to_owned(),
        type_desc: "PRIMARY KEY".to_owned(),
        columns: vec!["tenant_id".to_owned(), "id".to_owned()],
        definition: None,
    }];
    let order_constraints = vec![
        ConstraintInfo {
            name: "orders_pkey".to_owned(),
            type_desc: "PRIMARY KEY".to_owned(),
            columns: vec!["tenant_id".to_owned(), "id".to_owned()],
            definition: None,
        },
        ConstraintInfo {
            name: "fk_orders_customers".to_owned(),
            type_desc: "FOREIGN KEY".to_owned(),
            columns: vec!["tenant_id".to_owned(), "customer_id".to_owned()],
            definition: None,
        },
    ];

    let tables = [
        NativeTableInput {
            node: &customers,
            columns: &cust_cols,
            indexes: &[],
            constraints: &cust_constraints,
            comment: None,
            coverage: MetadataCoverage::Complete,
        },
        NativeTableInput {
            node: &orders,
            columns: &order_cols,
            indexes: &[],
            constraints: &order_constraints,
            comment: None,
            coverage: MetadataCoverage::Complete,
        },
    ];

    // Supply composite FK rows out of ordinal order to prove sorting works.
    let fk_rows = [
        NativeForeignKeyRow::new(
            "fk_orders_customers",
            Some("public".to_owned()),
            "orders",
            "customer_id",
            Some("public".to_owned()),
            "customers",
            "id",
        )
        .with_ordinal(2)
        .with_actions(Some(ReferentialAction::Cascade), None),
        NativeForeignKeyRow::new(
            "fk_orders_customers",
            Some("public".to_owned()),
            "orders",
            "tenant_id",
            Some("public".to_owned()),
            "customers",
            "tenant_id",
        )
        .with_ordinal(1)
        .with_actions(Some(ReferentialAction::Cascade), None),
    ];

    let views = [NativeViewRow {
        schema: Some("public".to_owned()),
        name: "customer_orders_v".to_owned(),
        materialized: false,
        definition: Some("SELECT tenant_id, id, customer_id FROM public.orders".to_owned()),
        columns: vec![
            core_col("tenant_id", 1, "integer"),
            core_col("id", 2, "integer"),
            core_col("customer_id", 3, "integer"),
        ],
        dependencies: vec!["public.orders".to_owned(), "public.customers".to_owned()],
        comment: None,
        provider_id: Some("9991".to_owned()),
        coverage: MetadataCoverage::Complete,
    }];

    let custom_types = [NativeCustomTypeRow {
        schema: Some("public".to_owned()),
        name: "order_status".to_owned(),
        kind: CustomTypeKind::Enum,
        definition: Some("'new', 'paid'".to_owned()),
        dependencies: Vec::new(),
        provider_id: Some("9990".to_owned()),
    }];

    let import = map_catalog_snapshot(&NativeCatalogSnapshot {
        source: CatalogRef::new(Dialect::Postgres, "shop_native"),
        tables: &tables,
        foreign_keys: &fk_rows,
        views: &views,
        custom_types: &custom_types,
        placeholders: &[],
        extra_diagnostics: &[],
    });

    assert!(
        import.diagnostics.is_empty(),
        "expected zero adapter-gap diagnostics, got {:?}",
        import.diagnostics
    );

    let materialized = materialize_diagram(
        &import,
        DiagramId::new(Uuid::from_u128(0x9999)),
        "Native Shop",
    );
    assert!(
        materialized.validation.is_empty(),
        "expected zero validation diagnostics, got {:?}",
        materialized.validation
    );
    assert_eq!(materialized.diagram.entities.len(), 3);
    assert_eq!(materialized.diagram.custom_types.len(), 1);
    assert_eq!(materialized.diagram.relationships.len(), 3); // 1 FK + 2 view deps

    let plan = plan_refresh(RefreshInput {
        source: materialized.source_id,
        dialect: Dialect::Postgres,
        baseline: &import,
        current: &import,
        diagram: &materialized.diagram,
        policy: RefreshPolicy::default(),
        renames: Vec::new(),
    });
    assert!(plan.is_noop());
}
