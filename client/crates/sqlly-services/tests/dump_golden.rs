//! Golden-file integration tests for `run_database_dump`.

use std::sync::Mutex;
use std::sync::{Arc, atomic::AtomicBool};

use async_trait::async_trait;
use sqlly_core::{
    CellValue, ConnectionProfile, ObjectKind, SecretProvider, SecretRef, StudioResult,
};
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::{
    BulkColumnRow, DefaultCatalogService, DefaultIntellisense, DumpContent, DumpLayout,
    DumpOptions, DumpPhase, DumpProgress, ForeignKeyRow, MetadataNode, MetadataService, QueryEvent,
    QueryExecutor, QueryHandle, Services, run_database_dump,
};
use sqlly_testkit::golden::GoldenTest;
use tempfile::tempdir;
use tokio::sync::mpsc;

struct FakeMetadata;

#[async_trait]
impl MetadataService for FakeMetadata {
    async fn list_schemas(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
    ) -> StudioResult<Vec<String>> {
        Ok(vec!["dbo".into()])
    }

    async fn list_tables(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        let _ = schema;
        Ok(vec![
            MetadataNode::new("customers", ObjectKind::Table).with_schema("dbo"),
            MetadataNode::new("orders", ObjectKind::Table).with_schema("dbo"),
            MetadataNode::new("audit", ObjectKind::Table).with_schema("dbo"),
        ])
    }

    async fn list_views(
        &self,
        _profile: &ConnectionProfile,
        database: &str,
        _schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(match database {
            "with_view" => vec![MetadataNode::new("totals", ObjectKind::View).with_schema("dbo")],
            _ => Vec::new(),
        })
    }

    async fn list_programmable_objects(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_columns(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: &str,
        _object: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_all_columns(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
    ) -> StudioResult<Vec<BulkColumnRow>> {
        Ok(vec![
            col("dbo", "customers", "id"),
            col("dbo", "customers", "name"),
            col("dbo", "orders", "id"),
            col("dbo", "orders", "customer_id"),
            col("dbo", "audit", "id"),
            col("dbo", "audit", "note"),
        ])
    }

    async fn list_foreign_keys(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
    ) -> StudioResult<Vec<ForeignKeyRow>> {
        Ok(vec![ForeignKeyRow {
            constraint_name: "fk_orders_customers".into(),
            from_schema: "dbo".into(),
            from_table: "orders".into(),
            from_column: "customer_id".into(),
            to_schema: "dbo".into(),
            to_table: "customers".into(),
            to_column: "id".into(),
        }])
    }

    async fn list_procedure_parameters(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: &str,
        _object: &str,
    ) -> StudioResult<Vec<sqlly_services::ProcedureParameter>> {
        Ok(Vec::new())
    }

    async fn list_indexes(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: &str,
        _table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_triggers(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: &str,
        _table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_constraints(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: &str,
        _table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }

    async fn list_statistics(
        &self,
        _profile: &ConnectionProfile,
        _database: &str,
        _schema: &str,
        _table: &str,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(Vec::new())
    }
}

fn col(schema: &str, object: &str, column: &str) -> BulkColumnRow {
    BulkColumnRow {
        schema: schema.into(),
        object: object.into(),
        column: column.into(),
        type_name: Some("int".into()),
        nullable: Some(true),
        is_identity: column == "id",
    }
}

struct FakeDumpQueries {
    executed: Mutex<Vec<String>>,
    /// End every table's data the way a producer that died does.
    stops_early: bool,
    /// Refuse to read any table's data.
    fails: bool,
    /// Catalog reads with one of these words end that way.
    lost_reads: &'static [&'static str],
    /// The server has no `information_schema.events`.
    no_events_list: bool,
}

impl FakeDumpQueries {
    fn new() -> Self {
        Self {
            executed: Mutex::new(Vec::new()),
            stops_early: false,
            fails: false,
            lost_reads: &[],
            no_events_list: false,
        }
    }

    fn column_row(name: &str) -> Vec<CellValue> {
        vec![
            CellValue::String(name.into()),
            CellValue::String("int".into()),
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
            CellValue::Bool(true),
            CellValue::Bool(name == "id"),
            CellValue::Null,
            CellValue::Null,
            CellValue::Bool(false),
            CellValue::Null,
            CellValue::Null,
            CellValue::Null,
        ]
    }

    fn data_rows(table: &str) -> Vec<Vec<CellValue>> {
        match table {
            "customers" => vec![
                vec![CellValue::I64(1), CellValue::String("Ann".into())],
                vec![CellValue::I64(2), CellValue::String("Bob".into())],
            ],
            "orders" => vec![
                vec![CellValue::I64(10), CellValue::I64(1)],
                vec![CellValue::I64(11), CellValue::I64(2)],
            ],
            _ => vec![
                vec![CellValue::I64(1), CellValue::String("seed".into())],
                vec![CellValue::I64(2), CellValue::String("audit".into())],
            ],
        }
    }
}

#[async_trait]
impl QueryExecutor for FakeDumpQueries {
    async fn execute(
        &self,
        _profile: &ConnectionProfile,
        sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        self.executed.lock().unwrap().push(sql.to_string());
        if self.fails && sql.starts_with("SELECT * FROM") {
            return Err(sqlly_core::StudioError::QueryExecution("gone".into()));
        }
        let (tx, rx) = mpsc::channel(16);
        if self.lost_reads.iter().any(|word| sql.contains(word)) {
            tx.send(QueryEvent::Cancelled).await.ok();
        } else if self.no_events_list && sql.contains("information_schema.events") {
            tx.send(QueryEvent::Error {
                message: "Unknown table 'events' in information_schema".into(),
            })
            .await
            .ok();
        } else if self.no_events_list && sql.contains("= 'events'") {
            // Its list of tables has no such row.
        } else if sql.to_ascii_uppercase().starts_with("SELECT * FROM") {
            let table = sql
                .rsplit('.')
                .next()
                .unwrap_or("")
                .trim_matches(|c| c == ';' || c == ']' || c == '"');
            let table = table.trim_matches(|c| c == '[');
            let columns: Vec<&str> = match table {
                "customers" => vec!["id", "name"],
                "orders" => vec!["id", "customer_id"],
                _ => vec!["id", "note"],
            };
            tx.send(QueryEvent::ResultSet {
                index: 0,
                columns: columns
                    .into_iter()
                    .map(|name| sqlly_core::ResultColumn {
                        name: name.into(),
                        data_type: "int".into(),
                        nullable: true,
                    })
                    .collect(),
            })
            .await
            .ok();
            tx.send(QueryEvent::Rows {
                index: 0,
                rows: Self::data_rows(table),
            })
            .await
            .ok();
            if self.stops_early {
                tx.send(QueryEvent::Cancelled).await.ok();
            }
        } else if [
            "pg_extension",
            "pg_sequence",
            "pg_rewrite",
            "zero_column_rows",
            "sys.external_tables",
        ]
        .iter()
        .any(|catalog| sql.contains(catalog))
        {
            // PostgreSQL's extension, sequence, dependency and zero-column
            // reads, and SQL Server's external tables: this database has none.
        } else if sql.contains("AS is_masked") {
            // Nothing in this database is masked or sparse.
            let rows = ["id", "name", "customer_id", "note"].map(|column| {
                let mut row = ["dbo", "t", column]
                    .map(|text| CellValue::String(text.into()))
                    .to_vec();
                row.extend([0, 0, 3, 16].map(CellValue::I64));
                row
            });
            let rows = rows.to_vec();
            tx.send(QueryEvent::Rows { index: 0, rows }).await.ok();
        } else if sql.to_ascii_uppercase().contains("FROM") {
            let table = ["customers", "orders", "audit"]
                .into_iter()
                .find(|t| sql.contains(t))
                .unwrap_or("audit");
            for col in match table {
                "customers" => ["id", "name"],
                "orders" => ["id", "customer_id"],
                _ => ["id", "note"],
            } {
                tx.send(QueryEvent::Rows {
                    index: 0,
                    rows: vec![Self::column_row(col)],
                })
                .await
                .ok();
            }
        }
        tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await.ok();
        Ok(QueryHandle {
            task_id: "dump-test".into(),
            events: rx,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

fn profile(db: DatabaseType) -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "dump-test",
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

fn services() -> Services {
    services_with(FakeDumpQueries::new())
}

fn services_with(queries: impl QueryExecutor + 'static) -> Services {
    let queries: Arc<dyn QueryExecutor> = Arc::new(queries);
    Services::from_parts(
        Arc::new(sqlly_services::DefaultConnectionManager::new()),
        Arc::new(DefaultIntellisense),
        queries,
        Arc::new(DefaultCatalogService::new()),
        Arc::new(FakeMetadata),
        Arc::new(sqlly_services::DefaultAdminToolsService),
        Arc::new(sqlly_services::DefaultRowEditingService::new(
            sqlly_services::TdsPool::new(),
        )),
    )
}

fn redact_timestamp(text: &str) -> String {
    text.lines()
        .map(|line| {
            if line.starts_with("-- Generated:") {
                "-- Generated: <redacted>"
            } else if line.starts_with("-- Version:") {
                // The dump header stamps the crate version, which changes on
                // every release. Redact it so the goldens don't churn per bump.
                "-- Version: <redacted>"
            } else {
                line
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn run_golden(db: DatabaseType, engine: &str) {
    run_golden_with(db, engine, &DumpOptions::default()).await;
}

async fn run_golden_with(db: DatabaseType, engine: &str, options: &DumpOptions) {
    let dir = tempdir().unwrap();
    let output = dir.path().join("dump.sql");
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_database_dump(
        &services(),
        &profile(db),
        "appdb",
        &output,
        options,
        cancel,
        &mut |_| {},
    )
    .await
    .unwrap();
    assert!(!report.cancelled);
    assert!(report.rows_written >= 6);
    let text = std::fs::read_to_string(&output).unwrap();
    let normalized = redact_timestamp(&text);
    let golden = format!(
        "{}/tests/golden/dump/{engine}.sql",
        env!("CARGO_MANIFEST_DIR")
    );
    if !GoldenTest::compare(&normalized, &golden).unwrap() {
        eprintln!("--- expected ({golden})");
        eprintln!("{}", std::fs::read_to_string(&golden).unwrap_or_default());
        eprintln!("--- actual");
        eprintln!("{normalized}");
        panic!("golden mismatch for {engine}; set SQLLY_UPDATE_GOLDEN=1 to refresh");
    }
}

#[tokio::test]
async fn golden_sqlserver() {
    run_golden(DatabaseType::SqlServer, "sqlserver").await;
}

#[tokio::test]
async fn golden_postgres() {
    run_golden(DatabaseType::Postgres, "postgres").await;
}

#[tokio::test]
async fn golden_mysql() {
    run_golden(DatabaseType::MySql, "mysql").await;
}

#[tokio::test]
async fn golden_sqlite() {
    run_golden(DatabaseType::Sqlite, "sqlite").await;
}

fn create_and_wrap(content: DumpContent) -> DumpOptions {
    DumpOptions {
        content,
        drop_if_exists: true,
        create_database: true,
        wrap_in_transaction: true,
        ..DumpOptions::default()
    }
}

/// CREATE DATABASE outside the transaction, then every GO batch (the
/// table's own trigger batches included) followed by the NOEXEC guard.
#[tokio::test]
async fn golden_sqlserver_create_database_in_a_transaction() {
    run_golden_with(
        DatabaseType::SqlServer,
        "sqlserver_create_wrap",
        &create_and_wrap(DumpContent::StructureAndData),
    )
    .await;
}

/// No CREATE DATABASE (a plain script cannot `\connect`); BEGIN/COMMIT
/// around the body.
#[tokio::test]
async fn golden_postgres_in_a_transaction() {
    run_golden_with(
        DatabaseType::Postgres,
        "postgres_create_wrap",
        &create_and_wrap(DumpContent::StructureAndData),
    )
    .await;
}

/// CREATE DATABASE + USE; no transaction, as MySQL commits DDL on its own.
#[tokio::test]
async fn golden_mysql_create_database() {
    run_golden_with(
        DatabaseType::MySql,
        "mysql_create_wrap",
        &create_and_wrap(DumpContent::StructureAndData),
    )
    .await;
}

/// A data-only MySQL dump is wrapped, and creates no database.
#[tokio::test]
async fn golden_mysql_data_only_in_a_transaction() {
    run_golden_with(
        DatabaseType::MySql,
        "mysql_data_only_wrap",
        &create_and_wrap(DumpContent::DataOnly),
    )
    .await;
}

/// SQLite dumps are one transaction already and have no database to
/// create: both options leave the dump exactly as it was.
#[tokio::test]
async fn golden_sqlite_ignores_create_database_and_wrap() {
    run_golden_with(
        DatabaseType::Sqlite,
        "sqlite",
        &DumpOptions {
            create_database: true,
            wrap_in_transaction: true,
            ..DumpOptions::default()
        },
    )
    .await;
}

#[tokio::test]
async fn file_per_object_manifest_orders_customers_before_orders() {
    let dir = tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_database_dump(
        &services(),
        &profile(DatabaseType::Postgres),
        "appdb",
        dir.path(),
        &DumpOptions {
            layout: DumpLayout::FilePerObject,
            ..Default::default()
        },
        cancel,
        &mut |_| {},
    )
    .await
    .unwrap();
    assert!(!report.cancelled);
    let manifest = std::fs::read_to_string(dir.path().join("manifest.sql")).unwrap();
    let customers = manifest.find("customers").unwrap_or(usize::MAX);
    let orders = manifest.find("orders").unwrap_or(usize::MAX);
    assert!(customers < orders);
}

/// An explicit structure order numbers the per-object files in that order
/// (the Deploy Cart's dependency order), and objects it doesn't name follow.
#[tokio::test]
async fn file_per_object_numbers_files_in_an_explicit_structure_order() {
    let dir = tempdir().unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let report = run_database_dump(
        &services(),
        &profile(DatabaseType::Postgres),
        "appdb",
        dir.path(),
        &DumpOptions {
            layout: DumpLayout::FilePerObject,
            content: DumpContent::StructureOnly,
            structure_order: Some(vec!["dbo.orders".into(), "dbo.customers".into()]),
            ..Default::default()
        },
        cancel,
        &mut |_| {},
    )
    .await
    .unwrap();
    let mut structure: Vec<String> = report
        .files
        .iter()
        .filter(|p| p.parent().and_then(|d| d.file_name()) == Some("structure".as_ref()))
        .filter_map(|p| p.file_name()?.to_str().map(str::to_string))
        .collect();
    structure.sort();
    assert_eq!(
        structure,
        vec![
            "001_dbo.orders.sql",
            "002_dbo.customers.sql",
            "003_dbo.audit.sql"
        ]
    );
    let manifest = std::fs::read_to_string(dir.path().join("manifest.sql")).unwrap();
    let orders = manifest.find("001_dbo.orders").expect("orders listed");
    let customers = manifest
        .find("002_dbo.customers")
        .expect("customers listed");
    assert!(
        orders < customers,
        "the manifest runs the files in number order"
    );
}

#[tokio::test]
async fn a_table_cut_off_by_a_lost_connection_is_reported() {
    let dir = tempdir().unwrap();
    let mut queries = FakeDumpQueries::new();
    queries.stops_early = true;
    std::fs::write(dir.path().join("dump.sql"), "the earlier dump").unwrap();
    let report = run_database_dump(
        &services_with(queries),
        &profile(DatabaseType::Postgres),
        "appdb",
        &dir.path().join("dump.sql"),
        &DumpOptions {
            content: DumpContent::DataOnly,
            ..Default::default()
        },
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .unwrap();
    let cut_off = report
        .warnings
        .iter()
        .filter(|w| w.fallback().contains("stopped before"))
        .count();
    assert_eq!(cut_off, 3, "one for each table: {:?}", report.warnings);
    assert_eq!(report.incomplete.len(), 3, "{:?}", report.incomplete);
    let earlier = std::fs::read_to_string(dir.path().join("dump.sql")).unwrap();
    assert_eq!(earlier, "the earlier dump");
    assert!(!report.is_complete());
    let kept = dir.path().join("dump.incomplete.sql");
    assert_eq!(report.saved_to, Some(kept.clone()));
    let script = std::fs::read_to_string(kept).unwrap();
    for table in &report.incomplete {
        let note = format!("-- INCOMPLETE: {table}");
        assert!(script.lines().any(|line| line == note), "{note}: {script}");
    }
}

#[tokio::test]
async fn unread_events_and_row_history_are_reported() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("dump.sql");
    let mut queries = FakeDumpQueries::new();
    queries.lost_reads = &["information_schema.events", "SYSTEM VERSIONED"];
    let report = run_database_dump(
        &services_with(queries),
        &profile(DatabaseType::MySql),
        "appdb",
        &output,
        &DumpOptions::default(),
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .unwrap();
    for unread in [
        "Scheduled events and packages could not be read",
        "System-versioned tables could not be read",
    ] {
        let found = report
            .warnings
            .iter()
            .filter(|w| w.fallback().starts_with(unread) && w.fallback().contains("stopped before"))
            .count();
        assert_eq!(found, 1, "{unread}: {:?}", report.warnings);
    }
    // Every table was read to its end, and the file holds no error text.
    assert!(report.incomplete.is_empty(), "{:?}", report.incomplete);
    let script = std::fs::read_to_string(&output).unwrap();
    assert!(script.contains("-- System-versioned tables could not be read"));
    assert!(!script.contains("stopped before"), "{script}");
}

#[tokio::test]
async fn a_server_without_events_causes_no_warning() {
    let dir = tempdir().unwrap();
    let mut queries = FakeDumpQueries::new();
    queries.no_events_list = true;
    let report = run_database_dump(
        &services_with(queries),
        &profile(DatabaseType::MySql),
        "appdb",
        &dir.path().join("dump.sql"),
        &DumpOptions::default(),
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .unwrap();
    let about_events = |w: &&sqlly_core::DisplayMessage| w.fallback().contains("Scheduled events");
    assert_eq!(report.warnings.iter().filter(about_events).count(), 0);
}

fn names(folder: &std::path::Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

/// A dump that ends early, whatever the reason, must not cost the file or
/// folder of an earlier one.
#[tokio::test]
async fn an_earlier_dump_survives_a_failed_and_a_cancelled_one() {
    for layout in [DumpLayout::SingleFile, DumpLayout::FilePerObject] {
        let dir = tempdir().unwrap();
        let (output, data) = match layout {
            DumpLayout::SingleFile => (dir.path().join("dump.sql"), dir.path().join("dump.sql")),
            DumpLayout::FilePerObject => (
                dir.path().join("dump"),
                dir.path().join("dump/data/004_dbo.audit.sql"),
            ),
        };
        let options = DumpOptions {
            layout,
            ..Default::default()
        };
        // `stop` is when to press Cancel.
        let dump = async |queries: FakeDumpQueries, stop: Option<fn(&DumpProgress) -> bool>| {
            let cancel = Arc::new(AtomicBool::new(false));
            let pressed = cancel.clone();
            run_database_dump(
                &services_with(queries),
                &profile(DatabaseType::Postgres),
                "appdb",
                &output,
                &options,
                cancel,
                &mut |progress| {
                    if stop.is_some_and(|stop| stop(&progress)) {
                        pressed.store(true, std::sync::atomic::Ordering::Relaxed);
                    }
                },
            )
            .await
        };
        let fails = || {
            let mut queries = FakeDumpQueries::new();
            queries.fails = true;
            queries
        };
        // Nothing was there before: nothing is there after.
        assert!(dump(fails(), None).await.is_err());
        assert!(names(dir.path()).is_empty(), "{:?}", names(dir.path()));

        let good = dump(FakeDumpQueries::new(), None).await.unwrap();
        assert!(good.is_complete());
        assert_eq!(good.saved_to.as_deref(), Some(output.as_path()));
        assert!(good.files.iter().all(|file| file.is_file()));
        let earlier = std::fs::read_to_string(&data).unwrap();
        assert!(earlier.contains("INSERT INTO"), "{earlier}");
        let before = names(output.parent().unwrap());

        assert!(dump(fails(), None).await.is_err());
        for stop in [
            (|p: &DumpProgress| p.phase == DumpPhase::Structure) as fn(&DumpProgress) -> bool,
            |p| p.phase == DumpPhase::Data,
            |p| p.rows_written > 0,
        ] {
            let report = dump(FakeDumpQueries::new(), Some(stop)).await.unwrap();
            assert!(report.cancelled && !report.is_complete());
            assert_eq!((report.files.len(), report.saved_to), (0, None));
        }
        assert_eq!(std::fs::read_to_string(&data).unwrap(), earlier);
        assert_eq!(names(output.parent().unwrap()), before);
        if layout == DumpLayout::FilePerObject {
            assert_eq!(
                names(&output),
                [
                    "00_header.sql",
                    "99_epilogue.sql",
                    "data",
                    "manifest.sql",
                    "structure"
                ]
            );
        }
    }
}

#[tokio::test]
async fn an_incomplete_folder_dump_is_kept_beside_the_earlier_one() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("dump");
    std::fs::create_dir(&output).unwrap();
    std::fs::write(output.join("manifest.sql"), "earlier").unwrap();
    let mut queries = FakeDumpQueries::new();
    queries.stops_early = true;
    let report = run_database_dump(
        &services_with(queries),
        &profile(DatabaseType::Postgres),
        "appdb",
        &output,
        &DumpOptions {
            layout: DumpLayout::FilePerObject,
            ..Default::default()
        },
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .unwrap();
    let kept = dir.path().join("dump.incomplete");
    assert_eq!(report.saved_to, Some(kept.clone()));
    assert_eq!(names(&output), ["manifest.sql"]);
    let read = |path: &std::path::Path| std::fs::read_to_string(path).unwrap();
    assert_eq!(read(&output.join("manifest.sql")), "earlier");
    // The manifest leads to the files that are there.
    let manifest = read(&kept.join("manifest.sql"));
    assert_eq!(manifest.lines().count(), report.files.len() - 1);
    for line in manifest.lines() {
        assert!(
            std::path::Path::new(line.trim_start_matches(":r ")).is_file(),
            "{line}"
        );
    }
}

/// The server answers, but shows no definition of the view.
#[tokio::test]
async fn a_missing_definition_makes_the_dump_incomplete() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("dump.sql");
    let report = run_database_dump(
        &services(),
        &profile(DatabaseType::MySql),
        "with_view",
        &output,
        &DumpOptions::default(),
        Arc::new(AtomicBool::new(false)),
        &mut |_| {},
    )
    .await
    .unwrap();
    assert!(!report.is_complete());
    assert!(report.incomplete.is_empty(), "{:?}", report.incomplete);
    assert!(
        report
            .missing_definitions
            .contains(&"dbo.totals".to_string()),
        "{:?}",
        report.missing_definitions
    );
    assert!(!output.exists());
    let script = std::fs::read_to_string(dir.path().join("dump.incomplete.sql")).unwrap();
    assert!(script.contains("-- SKIPPED:"), "{script}");
}

/// A MySQL server behind the connection's own rules, as the driver applies them.
#[derive(Default)]
struct MySqlServer {
    sent: Mutex<Vec<String>>,
    /// Shows no stored definition of this table.
    withholds: Option<&'static str>,
}

#[async_trait]
impl QueryExecutor for MySqlServer {
    async fn execute(
        &self,
        profile: &ConnectionProfile,
        sql: &str,
        _row_buffer: usize,
    ) -> StudioResult<QueryHandle> {
        sqlly_intel::query::safety::check_connection_policy_for(profile, sql)?;
        self.sent.lock().unwrap().push(sql.to_string());
        let text = |text: &str| CellValue::String(text.into());
        let named = ["customers", "orders", "audit"]
            .into_iter()
            .find(|table| sql.contains(table))
            .unwrap_or("audit");
        let rows = if sql.starts_with("SHOW CREATE TABLE") {
            if self.withholds == Some(named) {
                return Err(sqlly_core::StudioError::QueryExecution(
                    "SHOW command denied".into(),
                ));
            }
            let stored = format!(
                "CREATE TABLE `{named}` (\n  `id` int NOT NULL,\n  PRIMARY KEY (`id`),\n  \
                 CONSTRAINT `positive` CHECK ((`id` > 0))\n) ENGINE=InnoDB COLLATE=utf8mb4_bin"
            );
            vec![vec![text(named), text(&stored)]]
        } else if sql.starts_with("SHOW CREATE VIEW") {
            vec![vec![
                text("totals"),
                text("CREATE VIEW `totals` AS select 1 AS `one`"),
            ]]
        } else if sql.to_lowercase().contains("referenced_table_schema") {
            let key = ["to_parent", "dbo", "orders", "id", "dbo", "customers", "id"];
            vec![key.map(text).to_vec()]
        } else if sql.contains("c.column_type") {
            vec![vec![
                text("id"),
                text("int"),
                text("int"),
                CellValue::I64(0),
                text(""),
                CellValue::Null,
                text(""),
            ]]
        } else {
            Vec::new()
        };
        let (tx, rx) = mpsc::channel(4);
        tx.send(QueryEvent::Rows { index: 0, rows }).await.ok();
        tx.send(QueryEvent::Completed { elapsed_ms: 1 }).await.ok();
        Ok(QueryHandle {
            task_id: "dump-test".into(),
            events: rx,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

/// Without the stored definition a table loses its CHECK constraints,
/// collations and options, so the dump lacks something.
#[tokio::test]
async fn a_mysql_dump_is_complete_only_with_every_stored_definition() {
    for db in [DatabaseType::MySql, DatabaseType::MariaDb] {
        for selects_only in [false, true] {
            for withholds in [None, Some("orders")] {
                let case = format!("{db:?}, SELECT only: {selects_only}, without {withholds:?}");
                let dir = tempdir().unwrap();
                let output = dir.path().join("dump.sql");
                let mut profile = profile(db);
                profile.block_all_but_select = selects_only;
                let server = MySqlServer {
                    withholds,
                    ..Default::default()
                };
                let report = run_database_dump(
                    &services_with(server),
                    &profile,
                    "with_view",
                    &output,
                    &DumpOptions {
                        drop_if_exists: true,
                        ..Default::default()
                    },
                    Arc::new(AtomicBool::new(false)),
                    &mut |_| {},
                )
                .await
                .unwrap();
                let missing: Vec<String> = withholds
                    .iter()
                    .map(|table| format!("dbo.{table}"))
                    .collect();
                assert_eq!(report.missing_definitions, missing, "{case}");
                assert_eq!(report.is_complete(), withholds.is_none(), "{case}");
                assert_eq!(output.exists(), withholds.is_none(), "{case}");
                let script = std::fs::read_to_string(report.saved_to.unwrap()).unwrap();
                let whole = 3 - missing.len();
                assert_eq!(
                    script.matches("CHECK ((`id` > 0))").count(),
                    whole,
                    "{case}"
                );
                assert_eq!(
                    script.matches("COLLATE=utf8mb4_bin").count(),
                    whole,
                    "{case}"
                );
                assert!(script.contains("VIEW `totals`"), "{case}: {script}");
                assert!(
                    script.contains("CREATE TABLE `orders` ("),
                    "{case}: {script}"
                );
                let rebuilt_key = script.contains("REFERENCES `customers` (`id`)");
                assert_eq!(rebuilt_key, withholds.is_some(), "{case}: {script}");
                // It restores into a database of any name.
                let names_source = |line: &&str| !line.starts_with("--") && line.contains("`dbo`");
                assert_eq!(script.lines().find(names_source), None, "{case}");
                for table in &missing {
                    let told = |w: &sqlly_core::DisplayMessage| w.fallback().starts_with(table);
                    assert!(
                        report.warnings.iter().any(told),
                        "{case}: {:?}",
                        report.warnings
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn cancelling_before_the_data_leaves_no_file() {
    let dir = tempdir().unwrap();
    let output = dir.path().join("partial.sql");
    let cancel = Arc::new(AtomicBool::new(true));
    let report = run_database_dump(
        &services(),
        &profile(DatabaseType::Postgres),
        "appdb",
        &output,
        &DumpOptions {
            content: DumpContent::DataOnly,
            ..Default::default()
        },
        cancel,
        &mut |_| {},
    )
    .await
    .unwrap();
    assert!(report.cancelled);
    assert!(names(dir.path()).is_empty());
}
