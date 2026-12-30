//! The built-in dump against catalog fixtures shaped like a real server's:
//! the engine's own schemas and objects stay out, PostgreSQL user types and
//! non-public schemas are created before the tables that use them, and a
//! table with no readable columns never becomes `INSERT INTO t () …`.
//!
//! The fixtures stand in for a live PostgreSQL / SQL Server: the metadata
//! listings return what the real catalog queries return (system schemas
//! included, since the explorer shows them), and the dump's own catalog
//! queries are answered with rows in the shape `dump_catalog` documents.

use std::sync::{Arc, atomic::AtomicBool};

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionProfile, ObjectKind, SecretProvider, SecretRef, StudioResult,
};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::{
    BulkColumnRow, DefaultCatalogService, DefaultIntellisense, DumpContent, DumpOptions,
    DumpReport, ForeignKeyRow, MetadataNode, MetadataService, QueryEvent, QueryExecutor,
    QueryHandle, Services, run_database_dump,
};
use sqlly_testkit::golden::GoldenTest;
use tempfile::tempdir;
use tokio::sync::mpsc;

/// `(schema, table, columns)` of every relation the catalog lists.
type Table = (&'static str, &'static str, &'static [&'static str]);

struct Catalog {
    schemas: Vec<&'static str>,
    tables: Vec<Table>,
    routines: Vec<(&'static str, &'static str)>,
}

fn pg_catalog() -> Catalog {
    Catalog {
        schemas: vec![
            "information_schema",
            "pg_catalog",
            "pg_toast",
            "public",
            "sales",
        ],
        tables: vec![
            // The catalog's own tables: `list_all_columns` skips their
            // schema, so they have no columns (the VM dump wrote
            // `INSERT INTO "pg_catalog"."pg_type" () VALUES …`).
            ("pg_catalog", "pg_type", &[]),
            ("information_schema", "sql_features", &[]),
            ("public", "customers", &["id", "name"]),
            // Created by the PostGIS extension.
            ("public", "spatial_ref_sys", &["srid", "auth_name"]),
            ("sales", "orders", &["id", "customer_id", "status"]),
            // A user table whose columns the catalog did not return.
            ("sales", "ghost", &[]),
        ],
        routines: vec![
            ("pg_catalog", "path_n_eq"),
            ("information_schema", "_pg_expandarray"),
            ("public", "st_area"),
            ("sales", "order_total"),
        ],
    }
}

fn sqlserver_catalog() -> Catalog {
    Catalog {
        schemas: vec!["dbo", "INFORMATION_SCHEMA", "sys"],
        tables: vec![
            ("dbo", "Customers", &["CustomerID", "Name"]),
            ("dbo", "dtproperties", &["id"]),
            ("sys", "trace_xe_event_map", &["trace_event_id"]),
        ],
        routines: vec![
            ("dbo", "CustOrderHist"),
            ("dbo", "dt_verstamp006"),
            ("sys", "sp_dropdevice"),
        ],
    }
}

struct FakeMetadata(Catalog);

#[async_trait]
impl MetadataService for FakeMetadata {
    async fn list_schemas(&self, _: &ConnectionProfile, _: &str) -> StudioResult<Vec<String>> {
        Ok(self.0.schemas.iter().map(|s| s.to_string()).collect())
    }

    async fn list_tables(
        &self,
        _: &ConnectionProfile,
        _: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(self
            .0
            .tables
            .iter()
            .filter(|(s, _, _)| schema.is_none_or(|want| want == *s))
            .map(|(s, t, _)| MetadataNode::new(*t, ObjectKind::Table).with_schema(*s))
            .collect())
    }

    async fn list_views(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_programmable_objects(
        &self,
        _: &ConnectionProfile,
        _: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(self
            .0
            .routines
            .iter()
            .filter(|(s, _)| schema.is_none_or(|want| want == *s))
            .map(|(s, r)| MetadataNode::new(*r, ObjectKind::ScalarFunction).with_schema(*s))
            .collect())
    }

    async fn list_columns(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_all_columns(
        &self,
        _: &ConnectionProfile,
        _: &str,
    ) -> StudioResult<Vec<BulkColumnRow>> {
        Ok(self
            .0
            .tables
            .iter()
            .flat_map(|(schema, table, columns)| {
                columns.iter().map(|column| BulkColumnRow {
                    schema: schema.to_string(),
                    object: table.to_string(),
                    column: column.to_string(),
                    type_name: Some("integer".into()),
                    nullable: Some(true),
                    is_identity: false,
                })
            })
            .collect())
    }

    async fn list_foreign_keys(
        &self,
        _: &ConnectionProfile,
        _: &str,
    ) -> StudioResult<Vec<ForeignKeyRow>> {
        Ok(Vec::new())
    }

    async fn list_procedure_parameters(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<sqlly_services::ProcedureParameter>> {
        Ok(Vec::new())
    }

    async fn list_indexes(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_triggers(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_constraints(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_statistics(
        &self,
        _: &ConnectionProfile,
        _: &str,
        _: &str,
        _: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }
}

fn s(v: &str) -> CellValue {
    CellValue::String(v.into())
}

/// Answers the dump's own catalog queries with fixture rows, `SELECT *`
/// with each table's rows, and everything else (definition reads) with
/// nothing.
struct FakeQueries;

impl FakeQueries {
    fn rows_for(sql: &str) -> Vec<Vec<CellValue>> {
        if sql.contains("AS is_serial") {
            // The table snapshot's PostgreSQL column read; `sales.ghost`'s
            // columns stay unreadable.
            let column = |name: &str, ty: &str| {
                vec![
                    s(name),
                    s(ty),
                    CellValue::I64(1),
                    s(""),
                    s(""),
                    CellValue::Null,
                    CellValue::I64(0),
                    CellValue::I64(0),
                ]
            };
            if sql.contains(r#"'"public"."customers"'"#) {
                return vec![column("id", "integer"), column("name", "text")];
            }
            if sql.contains(r#"'"sales"."orders"'"#) {
                return vec![
                    column("id", "integer"),
                    column("customer_id", "integer"),
                    column("status", "sales.order_status"),
                ];
            }
            return Vec::new();
        }
        if sql.contains("'e' AS kind") {
            // PostgreSQL user types; enum labels out of order on purpose.
            return vec![
                vec![
                    s("sales"),
                    s("order_status"),
                    s("e"),
                    s("shipped"),
                    CellValue::F64(3.0),
                ],
                vec![
                    s("sales"),
                    s("order_status"),
                    s("e"),
                    s("new"),
                    CellValue::F64(1.0),
                ],
                vec![
                    s("sales"),
                    s("order_status"),
                    s("e"),
                    s("paid"),
                    CellValue::F64(2.0),
                ],
                vec![
                    s("sales"),
                    s("positive_money"),
                    s("d"),
                    s(
                        "numeric(12,2) CONSTRAINT positive_money_check CHECK ((VALUE > (0)::numeric))",
                    ),
                    CellValue::F64(0.0),
                ],
                // A type in a schema the dump does not cover.
                vec![
                    s("archive"),
                    s("old_status"),
                    s("e"),
                    s("gone"),
                    CellValue::F64(1.0),
                ],
            ];
        }
        if sql.contains("deptype = 'e'") {
            return vec![
                vec![s("public"), s("spatial_ref_sys")],
                vec![s("public"), s("st_area")],
            ];
        }
        if sql.contains("is_ms_shipped = 1") {
            return vec![
                vec![s("dbo"), s("dtproperties")],
                vec![s("dbo"), s("dt_verstamp006")],
                vec![s("sys"), s("trace_xe_event_map")],
            ];
        }
        if sql.to_ascii_uppercase().starts_with("SELECT * FROM") {
            if sql.contains("orders") {
                return vec![vec![CellValue::I64(10), CellValue::I64(1), s("paid")]];
            }
            return vec![vec![CellValue::I64(1), s("Ann")]];
        }
        Vec::new()
    }
}

#[async_trait]
impl QueryExecutor for FakeQueries {
    async fn execute(
        &self,
        _profile: &ConnectionProfile,
        sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        let (tx, rx) = mpsc::channel(16);
        let rows = Self::rows_for(sql);
        if !rows.is_empty() {
            tx.send(QueryEvent::Rows { index: 0, rows }).await.ok();
        }
        tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await.ok();
        Ok(QueryHandle {
            task_id: "dump-system-objects".into(),
            events: rx,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

fn services(catalog: Catalog) -> Services {
    Services::from_parts(
        Arc::new(sqlly_services::DefaultConnectionManager::new()),
        Arc::new(DefaultIntellisense),
        Arc::new(FakeQueries),
        Arc::new(DefaultCatalogService::new()),
        Arc::new(FakeMetadata(catalog)),
        Arc::new(sqlly_services::DefaultAdminToolsService),
        Arc::new(sqlly_services::DefaultRowEditingService::new(
            sqlly_services::TdsPool::new(),
        )),
    )
}

fn profile(db: DatabaseType) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "dump-system-objects",
        "localhost",
        "sa",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        },
    );
    profile.database_type = db;
    profile.database = Some("appdb".into());
    profile
}

async fn dump(db: DatabaseType, catalog: Catalog, opts: &DumpOptions) -> (String, DumpReport) {
    let dir = tempdir().unwrap();
    let output = dir.path().join("dump.sql");
    let report = run_database_dump(
        &services(catalog),
        &profile(db),
        "appdb",
        &output,
        opts,
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .unwrap();
    let saved_to = report.saved_to.as_ref().expect("a file");
    let text = std::fs::read_to_string(saved_to).unwrap();
    let redacted = text
        .lines()
        .map(|line| {
            if line.starts_with("-- Generated:") {
                "-- Generated: <redacted>"
            } else if line.starts_with("-- Version:") {
                "-- Version: <redacted>"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    (redacted, report)
}

fn assert_golden(text: &str, name: &str) {
    let golden = format!(
        "{}/tests/golden/dump/{name}.sql",
        env!("CARGO_MANIFEST_DIR")
    );
    if !GoldenTest::compare(text, &golden).unwrap() {
        eprintln!("--- expected ({golden})");
        eprintln!("{}", std::fs::read_to_string(&golden).unwrap_or_default());
        eprintln!("--- actual");
        eprintln!("{text}");
        panic!("golden mismatch for {name}; set SQLLY_UPDATE_GOLDEN=1 to refresh");
    }
}

fn warning_keys(report: &DumpReport) -> Vec<String> {
    report
        .warnings
        .iter()
        .filter_map(|w| w.key().map(str::to_string))
        .collect()
}

#[tokio::test]
async fn postgres_dump_leaves_out_the_catalog_and_extension_objects() {
    let (text, report) = dump(
        DatabaseType::Postgres,
        pg_catalog(),
        &DumpOptions::default(),
    )
    .await;
    for system in [
        "pg_catalog",
        "information_schema",
        "pg_toast",
        "spatial_ref_sys",
        "st_area",
        "path_n_eq",
    ] {
        assert!(
            !text.contains(system),
            "{system} leaked into the dump:\n{text}"
        );
    }
    assert!(!text.contains("() VALUES"), "{text}");
    assert!(
        text.contains("-- SKIPPED: sales.ghost data (no columns were found)"),
        "{text}"
    );
    assert!(
        warning_keys(&report).contains(&"services.dump.warnings.no_columns".to_string()),
        "{:?}",
        report.warnings
    );
    assert_eq!(report.incomplete, ["sales.ghost"], "its rows are missing");
    assert_golden(&text, "postgres_user_types");
}

/// With DROP, the tables go before the types they use, the types are
/// recreated, and each table is not dropped a second time.
#[tokio::test]
async fn postgres_dump_drops_tables_before_their_types() {
    let (text, _) = dump(
        DatabaseType::Postgres,
        pg_catalog(),
        &DumpOptions {
            drop_if_exists: true,
            content: DumpContent::StructureOnly,
            ..DumpOptions::default()
        },
    )
    .await;
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("{needle} missing:\n{text}"))
    };
    assert!(
        at(r#"DROP TABLE IF EXISTS "sales"."orders";"#)
            < at(r#"DROP TYPE IF EXISTS "sales"."order_status";"#)
    );
    assert!(
        at(r#"DROP DOMAIN IF EXISTS "sales"."positive_money";"#)
            < at(r#"DROP TYPE IF EXISTS "sales"."order_status";"#)
    );
    assert!(
        at(r#"DROP TYPE IF EXISTS "sales"."order_status";"#)
            < at(r#"CREATE TYPE "sales"."order_status""#)
    );
    assert_eq!(
        text.matches(r#"DROP TABLE IF EXISTS "sales"."orders";"#)
            .count(),
        1,
        "{text}"
    );
    assert_golden(&text, "postgres_user_types_drop");
}

/// Export Schema as SQL: only that schema's types, and its CREATE SCHEMA.
#[tokio::test]
async fn postgres_schema_export_creates_its_schema_and_types() {
    let (text, _) = dump(
        DatabaseType::Postgres,
        pg_catalog(),
        &DumpOptions {
            schemas: Some(vec!["sales".into()]),
            content: DumpContent::StructureOnly,
            ..DumpOptions::default()
        },
    )
    .await;
    assert!(
        text.contains(r#"CREATE SCHEMA IF NOT EXISTS "sales";"#),
        "{text}"
    );
    assert!(
        text.contains(r#"CREATE TYPE "sales"."order_status" AS ENUM ('new', 'paid', 'shipped');"#),
        "{text}"
    );
    assert!(!text.contains("public"), "{text}");
    assert!(!text.contains("archive"), "{text}");
}

/// Asked for by name, a system schema is still exported.
#[tokio::test]
async fn an_explicitly_requested_system_schema_is_exported() {
    let (text, _) = dump(
        DatabaseType::Postgres,
        pg_catalog(),
        &DumpOptions {
            schemas: Some(vec!["pg_catalog".into()]),
            content: DumpContent::StructureOnly,
            ..DumpOptions::default()
        },
    )
    .await;
    assert!(text.contains("path_n_eq"), "{text}");
}

/// Northwind on the VM: `sys.sp_dropdevice` and
/// `INSERT INTO [sys].[trace_xe_event_map]` were in the dump.
#[tokio::test]
async fn sqlserver_dump_leaves_out_sys_and_ms_shipped_objects() {
    let (text, _) = dump(
        DatabaseType::SqlServer,
        sqlserver_catalog(),
        &DumpOptions::default(),
    )
    .await;
    for system in [
        "[sys]",
        "trace_xe_event_map",
        "sp_dropdevice",
        "dtproperties",
        "dt_verstamp006",
        "INFORMATION_SCHEMA",
    ] {
        assert!(
            !text.contains(system),
            "{system} leaked into the dump:\n{text}"
        );
    }
    assert!(text.contains("INSERT INTO [dbo].[Customers]"), "{text}");
    // SQL Server dumps get no PostgreSQL prelude.
    assert!(!text.contains("CREATE SCHEMA"), "{text}");
}
