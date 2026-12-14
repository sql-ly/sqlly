//! Generates deterministic Diagram Studio fixtures for the docs screenshot and
//! product reel harness (`scripts/docs-shots/fixtures/diagrams/`).
//!
//! Run from the repository root:
//! ```bash
//! cargo run --manifest-path client/Cargo.toml -p sqlly-gpui --example seed_docs_diagrams
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use sqlly_diagram_geometry::layout::{LayoutMode, LayoutOptions};
use sqlly_diagram_io::dbml::emit_dbml;
use sqlly_diagram_io::sql::{IdSource, emit_ddl, import_ddl};
use sqlly_diagram_model::validation::validate_errors;
use sqlly_diagram_model::{
    Area, AreaId, Column, ColumnId, CustomType, CustomTypeKind, Diagram, DiagramId, Dialect,
    Entity, EntityId, EntityKind, LogicalPx, Note, NoteId, NoteStyle, Point, Rect, Rgba8, Size,
    TypeId,
};
use sqlly_diagram_storage::{DiagramRecord, DiagramRepository, FixedClock, SqliteRepository};
use uuid::Uuid;

struct SeqIds(u128);

impl IdSource for SeqIds {
    fn next_id(&mut self) -> Uuid {
        self.0 += 1;
        Uuid::from_u128(0xd1a9_5eed_0000_4000_8000_0000_0000_0000 | self.0)
    }
}

const ACME_DDL: &str = r#"
CREATE TABLE sales.customers (
    id BIGSERIAL PRIMARY KEY,
    email VARCHAR(255) NOT NULL UNIQUE,
    full_name VARCHAR(160) NOT NULL,
    tier VARCHAR(32) NOT NULL DEFAULT 'standard',
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE sales.addresses (
    id BIGSERIAL PRIMARY KEY,
    customer_id BIGINT NOT NULL REFERENCES sales.customers (id) ON DELETE CASCADE,
    label VARCHAR(40) NOT NULL,
    line1 VARCHAR(200) NOT NULL,
    city VARCHAR(100) NOT NULL,
    postal_code VARCHAR(24) NOT NULL,
    country_code CHAR(2) NOT NULL
);

CREATE TABLE sales.orders (
    id BIGSERIAL PRIMARY KEY,
    customer_id BIGINT NOT NULL REFERENCES sales.customers (id),
    shipping_address_id BIGINT NOT NULL REFERENCES sales.addresses (id),
    status VARCHAR(32) NOT NULL DEFAULT 'pending',
    currency CHAR(3) NOT NULL DEFAULT 'USD',
    subtotal_cents BIGINT NOT NULL,
    tax_cents BIGINT NOT NULL DEFAULT 0,
    placed_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE catalog.categories (
    id SERIAL PRIMARY KEY,
    parent_id INT REFERENCES catalog.categories (id),
    slug VARCHAR(120) NOT NULL UNIQUE,
    name VARCHAR(120) NOT NULL
);

CREATE TABLE catalog.suppliers (
    id SERIAL PRIMARY KEY,
    name VARCHAR(160) NOT NULL,
    contact_email VARCHAR(255) NOT NULL,
    lead_days INT NOT NULL DEFAULT 5
);

CREATE TABLE catalog.products (
    id BIGSERIAL PRIMARY KEY,
    category_id INT NOT NULL REFERENCES catalog.categories (id),
    supplier_id INT NOT NULL REFERENCES catalog.suppliers (id),
    sku VARCHAR(64) NOT NULL UNIQUE,
    name VARCHAR(200) NOT NULL,
    unit_price_cents BIGINT NOT NULL,
    archived_at TIMESTAMPTZ
);

CREATE TABLE catalog.warehouses (
    id SERIAL PRIMARY KEY,
    code VARCHAR(16) NOT NULL UNIQUE,
    region VARCHAR(40) NOT NULL,
    city VARCHAR(100) NOT NULL
);

CREATE TABLE catalog.inventory (
    warehouse_id INT NOT NULL REFERENCES catalog.warehouses (id),
    product_id BIGINT NOT NULL REFERENCES catalog.products (id),
    on_hand INT NOT NULL DEFAULT 0,
    reserved INT NOT NULL DEFAULT 0,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    PRIMARY KEY (warehouse_id, product_id)
);

CREATE TABLE sales.order_items (
    id BIGSERIAL PRIMARY KEY,
    order_id BIGINT NOT NULL REFERENCES sales.orders (id) ON DELETE CASCADE,
    product_id BIGINT NOT NULL REFERENCES catalog.products (id),
    quantity INT NOT NULL,
    unit_price_cents BIGINT NOT NULL,
    discount_cents BIGINT NOT NULL DEFAULT 0
);

CREATE TABLE billing.invoices (
    id BIGSERIAL PRIMARY KEY,
    order_id BIGINT NOT NULL UNIQUE REFERENCES sales.orders (id),
    invoice_number VARCHAR(48) NOT NULL UNIQUE,
    total_cents BIGINT NOT NULL,
    issued_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    paid_at TIMESTAMPTZ
);

CREATE TABLE billing.payments (
    id BIGSERIAL PRIMARY KEY,
    invoice_id BIGINT NOT NULL REFERENCES billing.invoices (id),
    method VARCHAR(32) NOT NULL,
    amount_cents BIGINT NOT NULL,
    provider_ref VARCHAR(120) NOT NULL UNIQUE,
    captured_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE TABLE sales.shipments (
    id BIGSERIAL PRIMARY KEY,
    order_id BIGINT NOT NULL REFERENCES sales.orders (id),
    warehouse_id INT NOT NULL REFERENCES catalog.warehouses (id),
    carrier VARCHAR(48) NOT NULL,
    tracking_number VARCHAR(96) NOT NULL,
    shipped_at TIMESTAMPTZ
);
"#;

const NORTHWIND_STAGING_DDL: &str = r#"
CREATE TABLE dbo.Categories (
    CategoryID INT IDENTITY(1,1) PRIMARY KEY,
    CategoryName NVARCHAR(60) NOT NULL,
    Description NVARCHAR(400)
);

CREATE TABLE dbo.Suppliers (
    SupplierID INT IDENTITY(1,1) PRIMARY KEY,
    CompanyName NVARCHAR(120) NOT NULL,
    Country NVARCHAR(60)
);

CREATE TABLE dbo.Products (
    ProductID INT IDENTITY(1,1) PRIMARY KEY,
    ProductName NVARCHAR(120) NOT NULL,
    SupplierID INT NOT NULL REFERENCES dbo.Suppliers (SupplierID),
    CategoryID INT NOT NULL REFERENCES dbo.Categories (CategoryID),
    UnitPrice DECIMAL(10,2) NOT NULL,
    UnitsInStock SMALLINT NOT NULL DEFAULT 0
);

CREATE TABLE dbo.Customers (
    CustomerID NCHAR(5) PRIMARY KEY,
    CompanyName NVARCHAR(120) NOT NULL,
    ContactName NVARCHAR(80),
    Country NVARCHAR(60)
);

CREATE TABLE dbo.Employees (
    EmployeeID INT IDENTITY(1,1) PRIMARY KEY,
    LastName NVARCHAR(40) NOT NULL,
    FirstName NVARCHAR(40) NOT NULL,
    ReportsTo INT REFERENCES dbo.Employees (EmployeeID)
);

CREATE TABLE dbo.Shippers (
    ShipperID INT IDENTITY(1,1) PRIMARY KEY,
    CompanyName NVARCHAR(120) NOT NULL,
    Phone NVARCHAR(40)
);

CREATE TABLE dbo.Orders (
    OrderID INT IDENTITY(1,1) PRIMARY KEY,
    CustomerID NCHAR(5) NOT NULL REFERENCES dbo.Customers (CustomerID),
    EmployeeID INT NOT NULL REFERENCES dbo.Employees (EmployeeID),
    ShipVia INT NOT NULL REFERENCES dbo.Shippers (ShipperID),
    OrderDate DATETIME2(0) NOT NULL,
    Freight DECIMAL(10,2) NOT NULL DEFAULT 0
);

CREATE TABLE dbo.OrderDetails (
    OrderID INT NOT NULL REFERENCES dbo.Orders (OrderID),
    ProductID INT NOT NULL REFERENCES dbo.Products (ProductID),
    UnitPrice DECIMAL(10,2) NOT NULL,
    Quantity SMALLINT NOT NULL,
    Discount REAL NOT NULL DEFAULT 0,
    PRIMARY KEY (OrderID, ProductID)
);
"#;

const ANALYTICS_DDL: &str = r#"
CREATE TABLE analytics.dim_dates (
    date_key INT PRIMARY KEY,
    calendar_date DATE NOT NULL,
    fiscal_quarter VARCHAR(8) NOT NULL,
    is_weekend TINYINT NOT NULL
);

CREATE TABLE analytics.dim_customers (
    customer_key BIGINT PRIMARY KEY,
    account_id BIGINT NOT NULL,
    segment VARCHAR(40) NOT NULL,
    region VARCHAR(40) NOT NULL
);

CREATE TABLE analytics.dim_products (
    product_key BIGINT PRIMARY KEY,
    sku VARCHAR(64) NOT NULL,
    category VARCHAR(80) NOT NULL,
    margin_band VARCHAR(24) NOT NULL
);

CREATE TABLE analytics.fact_orders (
    order_id BIGINT PRIMARY KEY,
    date_key INT NOT NULL REFERENCES analytics.dim_dates (date_key),
    customer_key BIGINT NOT NULL REFERENCES analytics.dim_customers (customer_key),
    product_key BIGINT NOT NULL REFERENCES analytics.dim_products (product_key),
    gross_cents BIGINT NOT NULL,
    net_cents BIGINT NOT NULL
);

CREATE TABLE analytics.fact_sessions (
    session_id BIGINT PRIMARY KEY,
    date_key INT NOT NULL REFERENCES analytics.dim_dates (date_key),
    customer_key BIGINT NOT NULL REFERENCES analytics.dim_customers (customer_key),
    channel VARCHAR(40) NOT NULL,
    events_count INT NOT NULL
);

CREATE TABLE analytics.agg_daily_revenue (
    date_key INT NOT NULL REFERENCES analytics.dim_dates (date_key),
    region VARCHAR(40) NOT NULL,
    orders_count BIGINT NOT NULL,
    revenue_cents BIGINT NOT NULL,
    PRIMARY KEY (date_key, region)
);
"#;

fn auto_layout(diagram: &mut Diagram, mode: LayoutMode) {
    let nodes: Vec<EntityId> = diagram.entities.keys().copied().collect();
    let edges: Vec<(EntityId, EntityId)> = diagram
        .relationships
        .values()
        .map(|r| (r.source_entity, r.target_entity))
        .collect();
    let empty_drag = BTreeMap::new();
    let sizes: BTreeMap<EntityId, sqlly_diagram_geometry::Size> = nodes
        .iter()
        .filter_map(|&id| {
            sqlly_diagram_scene::card_rect(diagram, id, &empty_drag).map(|rect| (id, rect.size))
        })
        .collect();
    let options = LayoutOptions {
        mode,
        layer_gap: sqlly_diagram_geometry::Fixed::from_f64(104.0).expect("layer_gap"),
        node_gap: sqlly_diagram_geometry::Fixed::from_f64(44.0).expect("node_gap"),
        ..LayoutOptions::default()
    };
    let positions =
        sqlly_diagram_geometry::layout::layout(&nodes, &edges, &sizes, &options, &|_| true)
            .expect("layout should succeed");
    for (eid, pt) in positions {
        diagram.layout.positions.insert(
            eid,
            Point {
                x: LogicalPx(pt.x.raw()),
                y: LogicalPx(pt.y.raw()),
            },
        );
    }
}

fn schema_bounds(diagram: &Diagram, members: &[EntityId]) -> Option<Rect> {
    let empty_drag = BTreeMap::new();
    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for &eid in members {
        let rect = sqlly_diagram_scene::card_rect(diagram, eid, &empty_drag)?;
        let x0 = rect.origin.x.raw();
        let y0 = rect.origin.y.raw();
        let x1 = x0 + rect.size.w.raw();
        let y1 = y0 + rect.size.h.raw();
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x1);
        max_y = max_y.max(y1);
    }
    if min_x == i64::MAX {
        return None;
    }
    let pad_x = 28 * 16;
    let pad_top = 44 * 16;
    let pad_bottom = 24 * 16;
    Some(Rect {
        origin: Point {
            x: LogicalPx(min_x - pad_x),
            y: LogicalPx(min_y - pad_top),
        },
        size: Size {
            w: LogicalPx((max_x - min_x) + pad_x * 2),
            h: LogicalPx((max_y - min_y) + pad_top + pad_bottom),
        },
    })
}

fn make_col(ids: &mut SeqIds, ordinal: u32, name: &str, raw_type: &str, nullable: bool) -> Column {
    Column {
        id: ColumnId::from(ids.next_id()),
        name: name.into(),
        ordinal,
        normalized_type: raw_type.to_lowercase(),
        raw_type: raw_type.into(),
        length: None,
        precision: None,
        scale: None,
        nullable,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    }
}

fn record_for(diagram: &Diagram, updated_at_millis: u64) -> DiagramRecord {
    DiagramRecord {
        id: diagram.id,
        name: diagram.name.clone(),
        dialect: diagram.dialect,
        head_revision: 0,
        snapshot_revision: 0,
        format_version: diagram.format_version,
        updated_at_millis,
    }
}

fn build_acme_commerce(ids: &mut SeqIds) -> Diagram {
    let acme_id = DiagramId::from(Uuid::from_u128(0xd1a9_0000_0001_4000_8000_0000_0000_0001));
    let mut diagram = import_ddl(
        ACME_DDL,
        Dialect::Postgres,
        acme_id,
        "Acme Commerce",
        ids,
        None,
    )
    .diagram;

    let sales_schema = diagram
        .schemas
        .values()
        .find(|s| s.name == "sales")
        .map(|s| s.id)
        .expect("sales schema");
    let billing_schema = diagram
        .schemas
        .values()
        .find(|s| s.name == "billing")
        .map(|s| s.id)
        .expect("billing schema");
    let catalog_schema = diagram
        .schemas
        .values()
        .find(|s| s.name == "catalog")
        .map(|s| s.id)
        .expect("catalog schema");

    // Add a realistic View in `sales` schema with projected columns.
    let view_id = EntityId::from(Uuid::from_u128(0xd1a9_0001_0001_4000_8000_0000_0000_0001));
    let view_cols = [
        make_col(ids, 0, "order_id", "bigint", false),
        make_col(ids, 1, "customer_name", "varchar(160)", false),
        make_col(ids, 2, "status", "varchar(32)", false),
        make_col(ids, 3, "total_cents", "bigint", true),
        make_col(ids, 4, "paid_at", "timestamptz", true),
    ];
    let col_ids: Vec<ColumnId> = view_cols.iter().map(|c| c.id).collect();
    let col_map: BTreeMap<ColumnId, Column> = view_cols.into_iter().map(|c| (c.id, c)).collect();
    let order_summary = Entity {
        id: view_id,
        schema: sales_schema,
        kind: EntityKind::View,
        name: "order_summary".into(),
        columns: col_ids,
        column_data: col_map,
        constraints: BTreeMap::new(),
        indexes: BTreeMap::new(),
        comment: Some("Rollup view joining orders, customers, and payment status.".into()),
        definition: Some(
            "SELECT o.id AS order_id, c.full_name AS customer_name, o.status, i.total_cents, i.paid_at\nFROM sales.orders o\nJOIN sales.customers c ON c.id = o.customer_id\nLEFT JOIN billing.invoices i ON i.order_id = o.id;"
                .into(),
        ),
        source_identity: None,
    };
    diagram.entities.insert(view_id, order_summary);

    // Add two custom enum types.
    let order_status_id = TypeId::from(Uuid::from_u128(0xd1a9_0002_0001_4000_8000_0000_0000_0001));
    diagram.custom_types.insert(
        order_status_id,
        CustomType {
            id: order_status_id,
            schema: Some(sales_schema),
            name: "order_status".into(),
            kind: CustomTypeKind::Enum,
            definition: Some("'pending', 'paid', 'packed', 'shipped', 'cancelled'".into()),
            dependencies: Vec::new(),
        },
    );
    let payment_method_id =
        TypeId::from(Uuid::from_u128(0xd1a9_0002_0002_4000_8000_0000_0000_0002));
    diagram.custom_types.insert(
        payment_method_id,
        CustomType {
            id: payment_method_id,
            schema: Some(billing_schema),
            name: "payment_method".into(),
            kind: CustomTypeKind::Enum,
            definition: Some("'card', 'ach', 'wire', 'apple_pay'".into()),
            dependencies: Vec::new(),
        },
    );

    // Subtle per-schema card header accents.
    let blue = Rgba8::new(0x3B, 0x82, 0xF6, 0xFF);
    let emerald = Rgba8::new(0x10, 0xB9, 0x81, 0xFF);
    let amber = Rgba8::new(0xF5, 0x9E, 0x0B, 0xFF);
    let mut catalog_members = Vec::new();
    let mut billing_members = Vec::new();
    for entity in diagram.entities.values() {
        if entity.schema == sales_schema {
            diagram.layout.entity_colors.insert(entity.id, blue);
        } else if entity.schema == catalog_schema {
            diagram.layout.entity_colors.insert(entity.id, emerald);
            catalog_members.push(entity.id);
        } else if entity.schema == billing_schema {
            diagram.layout.entity_colors.insert(entity.id, amber);
            billing_members.push(entity.id);
        }
    }

    for entity in diagram.entities.values_mut() {
        match entity.name.as_str() {
            "orders" => {
                entity.comment = Some(
                    "Core storefront orders; line-item prices are snapshotted at checkout.".into(),
                );
            }
            "products" => {
                entity.comment = Some(
                    "Soft-deleted via archived_at so historical invoices keep referential integrity."
                        .into(),
                );
            }
            "invoices" => {
                entity.comment = Some("One immutable invoice issued per confirmed order.".into());
            }
            _ => {}
        }
    }

    // Mark primary-key columns NOT NULL for realistic catalog metadata.
    for entity in diagram.entities.values_mut() {
        let pk_cols: Vec<ColumnId> = entity
            .constraints
            .values()
            .filter(|c| matches!(c.kind, sqlly_diagram_model::ConstraintKind::PrimaryKey))
            .flat_map(|c| c.columns.iter().copied())
            .collect();
        for cid in pk_cols {
            if let Some(col) = entity.column_data.get_mut(&cid) {
                col.nullable = false;
            }
        }
    }

    // Curated landscape layout (~1600×720) so fitted view renders every card
    // above the LOD detail threshold with zero overlaps between areas & notes.
    let placements: &[(&str, i64, i64)] = &[
        ("invoices", 40, 60),
        ("payments", 40, 320),
        ("customers", 420, 40),
        ("addresses", 420, 280),
        ("order_summary", 420, 515),
        ("orders", 785, 40),
        ("order_items", 785, 345),
        ("shipments", 785, 545),
        ("categories", 1150, 60),
        ("products", 1150, 250),
        ("suppliers", 1150, 535),
        ("warehouses", 1515, 140),
        ("inventory", 1515, 365),
    ];
    for &(table_name, x, y) in placements {
        if let Some(eid) = diagram
            .entities
            .values()
            .find(|e| e.name == table_name)
            .map(|e| e.id)
        {
            diagram.layout.positions.insert(
                eid,
                Point {
                    x: LogicalPx(x * 16),
                    y: LogicalPx(y * 16),
                },
            );
        }
    }

    if let Some(rect) = schema_bounds(&diagram, &catalog_members) {
        let id = AreaId::from(Uuid::from_u128(0xd1a9_0003_0001_4000_8000_0000_0000_0001));
        diagram.areas.insert(
            id,
            Area {
                id,
                parent: None,
                name: "Catalog & Inventory".into(),
                color: emerald,
                members: catalog_members,
                rect,
                collapsed: false,
            },
        );
    }
    if let Some(rect) = schema_bounds(&diagram, &billing_members) {
        let id = AreaId::from(Uuid::from_u128(0xd1a9_0003_0002_4000_8000_0000_0000_0002));
        diagram.areas.insert(
            id,
            Area {
                id,
                parent: None,
                name: "Billing".into(),
                color: amber,
                members: billing_members,
                rect,
                collapsed: false,
            },
        );
    }

    let note_id = NoteId::from(Uuid::from_u128(0xd1a9_0004_0001_4000_8000_0000_0000_0001));
    diagram.notes.insert(
        note_id,
        Note {
            id: note_id,
            text: "Checkout invariant:\norder_items.unit_price_cents snapshots\nproducts.unit_price_cents at checkout."
                .into(),
            anchor: None,
            style: NoteStyle {
                color: Rgba8::new(0xF5, 0x9E, 0x0B, 0xFF),
                font_size: LogicalPx(208),
            },
            rect: Rect {
                origin: Point {
                    x: LogicalPx(12 * 16),
                    y: LogicalPx(575 * 16),
                },
                size: Size {
                    w: LogicalPx(300 * 16),
                    h: LogicalPx(96 * 16),
                },
            },
        },
    );

    let errors = validate_errors(&diagram);
    assert!(
        errors.is_empty(),
        "Acme Commerce failed validation: {errors:?}"
    );
    diagram
}

fn build_northwind_staging(ids: &mut SeqIds) -> Diagram {
    let id = DiagramId::from(Uuid::from_u128(0xd1a9_0000_0002_4000_8000_0000_0000_0002));
    let mut diagram = import_ddl(
        NORTHWIND_STAGING_DDL,
        Dialect::SqlServer,
        id,
        "Northwind Staging",
        ids,
        None,
    )
    .diagram;
    auto_layout(&mut diagram, LayoutMode::DependencyLayered);
    assert!(validate_errors(&diagram).is_empty());
    diagram
}

fn build_analytics_warehouse(ids: &mut SeqIds) -> Diagram {
    let id = DiagramId::from(Uuid::from_u128(0xd1a9_0000_0003_4000_8000_0000_0000_0003));
    let mut diagram = import_ddl(
        ANALYTICS_DDL,
        Dialect::ClickHouse,
        id,
        "Analytics Warehouse",
        ids,
        None,
    )
    .diagram;
    auto_layout(&mut diagram, LayoutMode::DependencyLayered);
    assert!(validate_errors(&diagram).is_empty());
    diagram
}

fn build_enterprise_erp_84(ids: &mut SeqIds) -> Diagram {
    let domains: [(&str, &str, Rgba8, [&str; 14]); 6] = [
        (
            "core",
            "Core Platform",
            Rgba8::new(0x3B, 0x82, 0xF6, 0xFF),
            [
                "tenants",
                "organizations",
                "departments",
                "users",
                "roles",
                "permissions",
                "role_grants",
                "api_keys",
                "sessions",
                "audit_logs",
                "webhooks",
                "feature_flags",
                "currencies",
                "regions",
            ],
        ),
        (
            "sales",
            "Sales & CRM",
            Rgba8::new(0x10, 0xB9, 0x81, 0xFF),
            [
                "accounts",
                "contacts",
                "leads",
                "opportunities",
                "quotes",
                "quote_lines",
                "orders",
                "order_lines",
                "contracts",
                "subscriptions",
                "discounts",
                "campaigns",
                "territories",
                "commissions",
            ],
        ),
        (
            "catalog",
            "Product Catalog",
            Rgba8::new(0x8B, 0x5C, 0xF6, 0xFF),
            [
                "categories",
                "brands",
                "products",
                "variants",
                "sku_codes",
                "price_lists",
                "price_tiers",
                "bundles",
                "bundle_items",
                "attributes",
                "media_assets",
                "tax_classes",
                "reviews",
                "promotions",
            ],
        ),
        (
            "inventory",
            "Supply & Inventory",
            Rgba8::new(0xF5, 0x9E, 0x0B, 0xFF),
            [
                "warehouses",
                "zones",
                "bins",
                "stock_levels",
                "stock_moves",
                "reservations",
                "suppliers",
                "purchase_orders",
                "po_lines",
                "receipts",
                "shipments",
                "carriers",
                "lots",
                "cycle_counts",
            ],
        ),
        (
            "finance",
            "Finance & Ledger",
            Rgba8::new(0xEC, 0x48, 0x99, 0xFF),
            [
                "gl_accounts",
                "fiscal_periods",
                "journal_entries",
                "journal_lines",
                "invoices",
                "invoice_lines",
                "payments",
                "refunds",
                "credit_notes",
                "bank_accounts",
                "reconciliations",
                "tax_filings",
                "budgets",
                "cost_centers",
            ],
        ),
        (
            "analytics",
            "Analytics & BI",
            Rgba8::new(0x06, 0xB6, 0xD4, 0xFF),
            [
                "daily_kpis",
                "revenue_rollup",
                "cohort_metrics",
                "churn_signals",
                "funnel_steps",
                "attribution",
                "inventory_turns",
                "margin_summary",
                "cashflow_forecast",
                "sla_metrics",
                "alert_rules",
                "alert_events",
                "report_runs",
                "export_jobs",
            ],
        ),
    ];
    let mut ddl = String::new();
    for (d_idx, (schema, _, _, tables)) in domains.iter().enumerate() {
        for (t, table_name) in tables.iter().enumerate() {
            let table = format!("{schema}.{table_name}");
            ddl.push_str(&format!("CREATE TABLE {table} (\n"));
            ddl.push_str("    id BIGSERIAL PRIMARY KEY,\n");
            ddl.push_str("    code VARCHAR(48) NOT NULL,\n");
            ddl.push_str("    status VARCHAR(24) NOT NULL DEFAULT 'active',\n");
            ddl.push_str("    amount_cents BIGINT NOT NULL DEFAULT 0,\n");
            if t > 0 {
                let parent = format!("{schema}.{}", tables[(t - 1) / 2]);
                ddl.push_str(&format!(
                    "    parent_id BIGINT NOT NULL REFERENCES {parent} (id),\n"
                ));
            }
            if d_idx > 0 && t % 3 == 0 {
                let prev_schema = domains[d_idx - 1].0;
                let prev_table = format!("{prev_schema}.{}", domains[d_idx - 1].3[t % 6]);
                ddl.push_str(&format!(
                    "    ref_{prev_schema}_id BIGINT REFERENCES {prev_table} (id),\n"
                ));
            }
            ddl.push_str("    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()\n);\n\n");
        }
    }

    let id = DiagramId::from(Uuid::from_u128(0xd1a9_0000_0004_4000_8000_0000_0000_0004));
    let mut diagram = import_ddl(
        &ddl,
        Dialect::Postgres,
        id,
        "Enterprise ERP (84 tables)",
        ids,
        None,
    )
    .diagram;

    let schema_colors: BTreeMap<_, _> = diagram
        .schemas
        .values()
        .filter_map(|s| {
            domains
                .iter()
                .find(|(name, _, _, _)| *name == s.name)
                .map(|(_, _, color, _)| (s.id, *color))
        })
        .collect();
    for entity in diagram.entities.values() {
        if let Some(&color) = schema_colors.get(&entity.schema) {
            diagram.layout.entity_colors.insert(entity.id, color);
        }
    }

    // Place the 6 domains in a balanced 3x2 cluster grid (4 columns x 4 rows per
    // domain) with a colored Area around each domain so all 84 tables and 103
    // relationships read cleanly at ~30% zoom.
    let cluster_w = 1220_i64;
    let cluster_h = 980_i64;
    let cell_w = 275_i64;
    let cell_h = 215_i64;
    for (d_idx, (schema_name, area_title, color, tables)) in domains.iter().enumerate() {
        let cluster_col = (d_idx % 3) as i64;
        let cluster_row = (d_idx / 3) as i64;
        let base_x = cluster_col * cluster_w + 40;
        let base_y = cluster_row * cluster_h + 40;
        let mut members = Vec::new();
        for (t_idx, table_name) in tables.iter().enumerate() {
            if let Some(entity) = diagram.entities.values().find(|e| {
                e.name == *table_name
                    && diagram
                        .schemas
                        .get(&e.schema)
                        .is_some_and(|s| s.name == *schema_name)
            }) {
                let col = (t_idx % 4) as i64;
                let row = (t_idx / 4) as i64;
                diagram.layout.positions.insert(
                    entity.id,
                    Point {
                        x: LogicalPx((base_x + col * cell_w) * 16),
                        y: LogicalPx((base_y + row * cell_h) * 16),
                    },
                );
                members.push(entity.id);
            }
        }
        if let Some(rect) = schema_bounds(&diagram, &members) {
            let area_id = AreaId::from(Uuid::from_u128(
                0xd1a9_0084_0001_4000_8000_0000_0000_0001 + d_idx as u128,
            ));
            diagram.areas.insert(
                area_id,
                Area {
                    id: area_id,
                    parent: None,
                    name: (*area_title).into(),
                    color: *color,
                    members,
                    rect,
                    collapsed: false,
                },
            );
        }
    }

    assert!(validate_errors(&diagram).is_empty());
    diagram
}

fn main() {
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf();
    let out_dir = repo_root.join("scripts/docs-shots/fixtures/diagrams");
    std::fs::create_dir_all(&out_dir).expect("create fixtures/diagrams dir");

    let db_path = out_dir.join("diagrams.sqlite");
    for suffix in ["", "-wal", "-shm"] {
        let p = PathBuf::from(format!("{}{}", db_path.display(), suffix));
        let _ = std::fs::remove_file(p);
    }
    let _ = std::fs::remove_dir_all(out_dir.join("backups"));

    let base_ms: u64 = 1_797_120_000_000;
    let clock = Arc::new(FixedClock::new(base_ms));
    let repo = SqliteRepository::open(&db_path, clock.clone()).expect("open SqliteRepository");

    let mut ids = SeqIds(0);
    let erp = build_enterprise_erp_84(&mut ids);
    let analytics = build_analytics_warehouse(&mut ids);
    let northwind = build_northwind_staging(&mut ids);
    let acme = build_acme_commerce(&mut ids);

    let t_erp = base_ms - 3 * 3_600_000;
    clock.set(t_erp);
    repo.create(record_for(&erp, t_erp), &erp)
        .expect("create erp");

    let t_analytics = base_ms - 2 * 3_600_000;
    clock.set(t_analytics);
    repo.create(record_for(&analytics, t_analytics), &analytics)
        .expect("create analytics");

    let t_nw = base_ms - 3_600_000;
    clock.set(t_nw);
    repo.create(record_for(&northwind, t_nw), &northwind)
        .expect("create northwind");

    clock.set(base_ms);
    repo.create(record_for(&acme, base_ms), &acme)
        .expect("create acme");

    clock.set(base_ms + 60_000);
    repo.snapshot_now(acme.id, &acme).expect("snapshot 1");
    clock.set(base_ms + 180_000);
    repo.snapshot_now(acme.id, &acme).expect("snapshot 2");

    let dbml = emit_dbml(&acme);
    std::fs::write(out_dir.join("acme-commerce.dbml"), &dbml.dbml).expect("write dbml");
    let sql = emit_ddl(&acme, Dialect::Postgres);
    std::fs::write(out_dir.join("acme-commerce.sql"), &sql.sql).expect("write sql");

    drop(repo);
    println!(
        "Seeded {} (4 diagrams: Acme={} entities/{} rels, Northwind={} entities, Analytics={} entities, ERP={} entities/{} rels)",
        db_path.display(),
        acme.entities.len(),
        acme.relationships.len(),
        northwind.entities.len(),
        analytics.entities.len(),
        erp.entities.len(),
        erp.relationships.len(),
    );
}
