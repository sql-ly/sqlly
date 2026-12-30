//! The built-in PostgreSQL dump restores into an empty database, and over
//! an earlier restore when Drop objects if they exist is ticked.
//!
//! The fixture is the VM's `retest_src` database: the citext and pgcrypto
//! extensions, an enum and a domain in schema `sales`, a view on a table
//! (and a view on that view, and a materialized view), a table with no
//! columns, a serial column, an identity column, a column on its own
//! renamed sequence, and a default drawing from a sequence no column owns.
//! The VM dump of it failed on a fresh database (`type "citext" does not
//! exist`) and over an earlier restore (`cannot drop table sales.people
//! because other objects depend on it`), skipped `sales.no_cols`, and
//! turned the serial into an identity column.
//!
//! No live server is involved: the catalog reads are answered with rows in
//! the shapes `dump_catalog` and the table snapshot document. Whether the
//! script really restores is re-verified against PostgreSQL on the VM; the
//! order test below checks the statement order the restore depends on.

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

/// `(schema, table, catalog columns)`; `sales.no_cols` really has none.
const TABLES: &[(&str, &str, &[&str])] = &[
    ("public", "floats", &["id", "v"]),
    ("sales", "defaults_only", &["id", "created"]),
    ("sales", "no_cols", &[]),
    ("sales", "people", &["id", "name", "mood", "qty", "token"]),
    ("sales", "tickets", &["id", "ref"]),
];

const VIEWS: &[&str] = &["a_happy_names", "happy_folks", "mood_counts"];

const ROUTINES: &[&str] = &["people_named", "touch_updated"];

struct FakeMetadata;

#[async_trait]
impl MetadataService for FakeMetadata {
    async fn list_schemas(&self, _: &ConnectionProfile, _: &str) -> StudioResult<Vec<String>> {
        Ok(["information_schema", "pg_catalog", "public", "sales"]
            .iter()
            .map(|s| s.to_string())
            .collect())
    }

    async fn list_tables(
        &self,
        _: &ConnectionProfile,
        _: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        Ok(TABLES
            .iter()
            .filter(|(s, _, _)| schema.is_none_or(|want| want == *s))
            .map(|(s, t, _)| MetadataNode::new(*t, ObjectKind::Table).with_schema(*s))
            .collect())
    }

    async fn list_views(
        &self,
        _: &ConnectionProfile,
        _: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        if schema.is_some_and(|s| s != "sales") {
            return Ok(Vec::new());
        }
        Ok(VIEWS
            .iter()
            .map(|v| MetadataNode::new(*v, ObjectKind::View).with_schema("sales"))
            .collect())
    }

    async fn list_programmable_objects(
        &self,
        _: &ConnectionProfile,
        _: &str,
        schema: Option<&str>,
    ) -> StudioResult<Vec<MetadataNode>> {
        if schema.is_some_and(|s| s != "sales") {
            return Ok(Vec::new());
        }
        Ok(ROUTINES
            .iter()
            .map(|r| MetadataNode::new(*r, ObjectKind::ScalarFunction).with_schema("sales"))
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
        Ok(TABLES
            .iter()
            .flat_map(|(schema, table, columns)| {
                columns.iter().map(|column| BulkColumnRow {
                    schema: schema.to_string(),
                    object: table.to_string(),
                    column: column.to_string(),
                    type_name: Some("integer".into()),
                    nullable: Some(true),
                    is_identity: *column == "id" && *table != "floats",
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

fn i(v: i64) -> CellValue {
    CellValue::I64(v)
}

const NULL: CellValue = CellValue::Null;

/// One `pg_attribute` row of the snapshot's column read: name, type,
/// nullable, identity kind, generated kind, default, is_serial,
/// serial_standard.
fn column(
    name: &str,
    ty: &str,
    nullable: bool,
    identity: &str,
    default: Option<&str>,
    serial: (bool, bool),
) -> Vec<CellValue> {
    vec![
        s(name),
        s(ty),
        i(nullable as i64),
        s(identity),
        s(""),
        default.map(s).unwrap_or(NULL),
        i(serial.0 as i64),
        i(serial.1 as i64),
    ]
}

fn table_columns(sql: &str) -> Vec<Vec<CellValue>> {
    let none = (false, false);
    if sql.contains(r#"'"public"."floats"'"#) {
        return vec![
            column("id", "integer", false, "", None, none),
            column("v", "double precision", true, "", None, none),
        ];
    }
    if sql.contains(r#"'"sales"."defaults_only"'"#) {
        return vec![
            column(
                "id",
                "integer",
                false,
                "",
                Some("nextval('sales.defaults_only_id_seq'::regclass)"),
                (true, true),
            ),
            column(
                "created",
                "timestamp with time zone",
                false,
                "",
                Some("now()"),
                none,
            ),
        ];
    }
    if sql.contains(r#"'"sales"."people"'"#) {
        return vec![
            column("id", "integer", false, "d", None, none),
            column("name", "citext", false, "", None, none),
            column("mood", "sales.mood", true, "", None, none),
            column("qty", "sales.positive_int", true, "", None, none),
            column("token", "uuid", true, "", Some("gen_random_uuid()"), none),
        ];
    }
    if sql.contains(r#"'"sales"."tickets"'"#) {
        return vec![
            // Owned by the column but renamed and stepping by 10: not
            // something `serial` makes.
            column(
                "id",
                "integer",
                false,
                "",
                Some("nextval('sales.ticket_numbers'::regclass)"),
                (true, false),
            ),
            column(
                "ref",
                "bigint",
                true,
                "",
                Some("nextval('sales.shared_refs'::regclass)"),
                none,
            ),
        ];
    }
    Vec::new()
}

/// One sequence row of `pg_sequences_sql()`.
fn sequence(
    name: &str,
    ty: &str,
    start: &str,
    increment: &str,
    last: Option<&str>,
    owner: Option<(&str, &str)>,
    as_serial: bool,
) -> Vec<CellValue> {
    let max = if ty == "bigint" {
        "9223372036854775807"
    } else {
        "2147483647"
    };
    let owned = |v: &str| if owner.is_some() { s(v) } else { NULL };
    vec![
        s("sales"),
        s(name),
        s(ty),
        s(start),
        s(increment),
        s("1"),
        s(max),
        s("1"),
        i(0),
        last.map(s).unwrap_or(NULL),
        i(1),
        owned("sales"),
        owner.map(|(t, _)| s(t)).unwrap_or(NULL),
        owned("id"),
        owner.map(|(_, k)| s(k)).unwrap_or(NULL),
        i(as_serial as i64),
    ]
}

fn definition(sql: &str) -> Vec<Vec<CellValue>> {
    let named = |name: &str| sql.contains(&format!("= '{name}'"));
    let body = if named("happy_folks") {
        "CREATE OR REPLACE VIEW sales.happy_folks AS\n SELECT id,\n    name\n   FROM sales.people\n  WHERE mood = 'happy'::sales.mood"
    } else if named("a_happy_names") {
        "CREATE OR REPLACE VIEW sales.a_happy_names AS\n SELECT name\n   FROM sales.happy_folks"
    } else if named("mood_counts") {
        "CREATE MATERIALIZED VIEW sales.mood_counts AS\n SELECT mood,\n    count(*) AS n\n   FROM sales.people\n  GROUP BY mood"
    } else if named("people_named") {
        "CREATE OR REPLACE FUNCTION sales.people_named(p text)\n RETURNS SETOF sales.people\n LANGUAGE sql\nAS $function$ SELECT * FROM sales.people WHERE name = p $function$"
    } else if named("touch_updated") {
        "CREATE OR REPLACE FUNCTION sales.touch_updated()\n RETURNS trigger\n LANGUAGE plpgsql\nAS $function$ BEGIN RETURN NEW; END $function$"
    } else {
        return Vec::new();
    };
    vec![vec![s(body)]]
}

struct FakeQueries;

impl FakeQueries {
    fn rows_for(sql: &str) -> Vec<Vec<CellValue>> {
        if sql.contains("AS is_serial") {
            return table_columns(sql);
        }
        if sql.contains("AS zero_column_table") {
            return if sql.contains(r#""sales"."no_cols""#) {
                vec![vec![s("r")]]
            } else {
                Vec::new()
            };
        }
        if sql.contains("zero_column_rows") {
            return if sql.contains(r#""sales"."no_cols""#) {
                vec![vec![i(2), i(0)]]
            } else {
                Vec::new()
            };
        }
        if sql.contains("pg_catalog.pg_extension") {
            return vec![
                vec![s("citext"), s("public")],
                vec![s("pgcrypto"), s("public")],
            ];
        }
        if sql.contains("FROM pg_catalog.pg_sequence s") && sql.contains("as_serial") {
            return vec![
                sequence(
                    "defaults_only_id_seq",
                    "integer",
                    "1",
                    "1",
                    Some("1"),
                    Some(("defaults_only", "a")),
                    true,
                ),
                sequence(
                    "people_id_seq",
                    "integer",
                    "1",
                    "1",
                    Some("3"),
                    Some(("people", "i")),
                    false,
                ),
                sequence("shared_refs", "bigint", "1", "1", Some("7"), None, false),
                sequence(
                    "ticket_numbers",
                    "integer",
                    "100",
                    "10",
                    Some("130"),
                    Some(("tickets", "a")),
                    false,
                ),
                sequence("unused_seq", "bigint", "1", "1", None, None, false),
            ];
        }
        if sql.starts_with("SELECT vn.nspname, v.relname, v.relkind::text") {
            let dep = |name: &str, kind: &str, on: Option<&str>| {
                vec![
                    s("sales"),
                    s(name),
                    s(kind),
                    on.map(|_| s("sales")).unwrap_or(NULL),
                    on.map(s).unwrap_or(NULL),
                ]
            };
            return vec![
                dep("happy_folks", "v", Some("people")),
                dep("a_happy_names", "v", Some("happy_folks")),
                dep("mood_counts", "m", Some("people")),
                dep("people_named", "f", Some("people")),
                dep("happy_folks", "v", None),
                dep("a_happy_names", "v", None),
                dep("mood_counts", "m", None),
            ];
        }
        if sql.contains("'e' AS kind") {
            return vec![
                vec![
                    s("sales"),
                    s("mood"),
                    s("e"),
                    s("happy"),
                    CellValue::F64(1.0),
                ],
                vec![s("sales"), s("mood"), s("e"), s("sad"), CellValue::F64(2.0)],
                vec![s("sales"), s("mood"), s("e"), s("meh"), CellValue::F64(3.0)],
                vec![
                    s("sales"),
                    s("positive_int"),
                    s("d"),
                    s("integer CONSTRAINT positive_int_check CHECK ((VALUE > 0))"),
                    CellValue::F64(0.0),
                ],
            ];
        }
        if sql.contains("CREATE OR REPLACE VIEW ' ||") {
            return definition(sql);
        }
        if sql.contains("con.contype = 'p'") && sql.contains("key_ordinal") {
            return ["floats", "defaults_only", "people", "tickets"]
                .iter()
                .map(|t| {
                    let schema = if *t == "floats" { "public" } else { "sales" };
                    vec![s(schema), s(t), s("id"), i(1)]
                })
                .collect();
        }
        if sql.to_ascii_uppercase().starts_with("SELECT * FROM") {
            if sql.contains("floats") {
                return vec![vec![i(1), CellValue::F64(1.5)]];
            }
            if sql.contains("defaults_only") {
                return vec![vec![i(1), s("2026-12-03 12:43:41.066638-06")]];
            }
            if sql.contains("people") {
                return vec![
                    vec![
                        i(1),
                        s("Ann"),
                        s("happy"),
                        i(3),
                        s("5794b3c4-db53-42f1-b044-c9031c612cef"),
                    ],
                    vec![i(2), s("Bob"), s("sad"), i(7), NULL],
                    vec![i(3), s("Cy"), NULL, NULL, NULL],
                ];
            }
            if sql.contains("tickets") {
                return vec![vec![i(130), i(7)]];
            }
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
            task_id: "dump-pg-restore".into(),
            events: rx,
        })
    }

    async fn cancel(&self, _task_id: &str) -> StudioResult<()> {
        Ok(())
    }
}

fn services() -> Services {
    Services::from_parts(
        Arc::new(sqlly_services::DefaultConnectionManager::new()),
        Arc::new(DefaultIntellisense),
        Arc::new(FakeQueries),
        Arc::new(DefaultCatalogService::new()),
        Arc::new(FakeMetadata),
        Arc::new(sqlly_services::DefaultAdminToolsService),
        Arc::new(sqlly_services::DefaultRowEditingService::new(
            sqlly_services::TdsPool::new(),
        )),
    )
}

fn profile() -> ConnectionProfile {
    let mut profile = ConnectionProfile::sql_login(
        "dump-pg-restore",
        "localhost",
        "postgres",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: "k".into(),
        },
    );
    profile.database_type = DatabaseType::Postgres;
    profile.database = Some("retest_src".into());
    profile
}

async fn dump(opts: &DumpOptions) -> (String, DumpReport) {
    let dir = tempdir().unwrap();
    let output = dir.path().join("dump.sql");
    let report = run_database_dump(
        &services(),
        &profile(),
        "retest_src",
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

fn with_drop() -> DumpOptions {
    DumpOptions {
        drop_if_exists: true,
        ..DumpOptions::default()
    }
}

// ---------------------------------------------------------------------------
// A statement-order model of the script: what a restore runs, in order.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    Set,
    DropView,
    DropTable,
    DropRoutine,
    DropSequence,
    DropType,
    CreateSchema,
    CreateExtension,
    CreateType,
    CreateSequence,
    CreateRoutine,
    CreateTable,
    OwnedBy,
    CreateView,
    Insert,
    Setval,
    Refresh,
    Other,
}

/// `(kind, object)` per statement, comments left out. Statements end with
/// `;` at the end of a line (the dump's own layout).
fn statements(script: &str) -> Vec<(Kind, String)> {
    let mut out = Vec::new();
    let mut current = String::new();
    for line in script.lines() {
        let trimmed = line.trim();
        if current.is_empty() && (trimmed.is_empty() || trimmed.starts_with("--")) {
            continue;
        }
        if !current.is_empty() {
            current.push('\n');
        }
        current.push_str(line);
        if trimmed.ends_with(';') {
            out.push(classify(&current));
            current.clear();
        }
    }
    assert!(
        current.trim().is_empty(),
        "unterminated statement: {current}"
    );
    out
}

fn classify(stmt: &str) -> (Kind, String) {
    let upper = stmt.to_ascii_uppercase();
    let words: Vec<&str> = stmt.split_whitespace().collect();
    let name_after = |n: usize| {
        words
            .get(n)
            .map(|w| {
                w.trim_end_matches(';')
                    .split('(')
                    .next()
                    .unwrap_or("")
                    .replace('"', "")
            })
            .unwrap_or_default()
    };
    let kind = if upper.starts_with("SET ") || upper == "BEGIN;" || upper == "COMMIT;" {
        Kind::Set
    } else if upper.starts_with("DROP VIEW") {
        return (Kind::DropView, name_after(4));
    } else if upper.starts_with("DROP MATERIALIZED VIEW") {
        return (Kind::DropView, name_after(5));
    } else if upper.starts_with("DROP TABLE") {
        return (Kind::DropTable, name_after(4));
    } else if upper.starts_with("DROP FUNCTION") || upper.starts_with("DROP PROCEDURE") {
        return (Kind::DropRoutine, name_after(4));
    } else if upper.starts_with("DROP SEQUENCE") {
        return (Kind::DropSequence, name_after(4));
    } else if upper.starts_with("DROP TYPE") || upper.starts_with("DROP DOMAIN") {
        return (Kind::DropType, name_after(4));
    } else if upper.starts_with("DROP EXTENSION") {
        panic!("a dump never drops an extension: {stmt}");
    } else if upper.starts_with("CREATE SCHEMA") {
        return (Kind::CreateSchema, name_after(5));
    } else if upper.starts_with("CREATE EXTENSION") {
        return (Kind::CreateExtension, name_after(5));
    } else if upper.starts_with("CREATE TYPE") || upper.starts_with("CREATE DOMAIN") {
        return (Kind::CreateType, name_after(2));
    } else if upper.starts_with("CREATE SEQUENCE") {
        return (Kind::CreateSequence, name_after(5));
    } else if upper.starts_with("CREATE OR REPLACE FUNCTION")
        || upper.starts_with("CREATE FUNCTION")
        || upper.starts_with("CREATE OR REPLACE PROCEDURE")
    {
        let at = if upper.starts_with("CREATE OR") { 4 } else { 2 };
        return (Kind::CreateRoutine, name_after(at));
    } else if upper.starts_with("CREATE TABLE") {
        return (Kind::CreateTable, name_after(2));
    } else if upper.starts_with("ALTER SEQUENCE") && upper.contains("OWNED BY") {
        return (Kind::OwnedBy, name_after(2));
    } else if upper.starts_with("CREATE OR REPLACE VIEW") {
        return (Kind::CreateView, name_after(4));
    } else if upper.starts_with("CREATE VIEW") || upper.starts_with("CREATE MATERIALIZED VIEW") {
        let at = if upper.starts_with("CREATE VIEW") {
            2
        } else {
            3
        };
        return (Kind::CreateView, name_after(at));
    } else if upper.starts_with("INSERT INTO") {
        assert!(!stmt.contains("() VALUES"), "empty column list: {stmt}");
        return (Kind::Insert, name_after(2));
    } else if upper.contains("SETVAL(") {
        Kind::Setval
    } else if upper.starts_with("REFRESH MATERIALIZED VIEW") {
        return (Kind::Refresh, name_after(3));
    } else {
        Kind::Other
    };
    (kind, String::new())
}

fn first(stmts: &[(Kind, String)], kind: Kind, name: &str) -> usize {
    stmts
        .iter()
        .position(|(k, n)| *k == kind && n == name)
        .unwrap_or_else(|| panic!("no {kind:?} {name} in {stmts:#?}"))
}

fn all(stmts: &[(Kind, String)], kind: Kind) -> Vec<usize> {
    stmts
        .iter()
        .enumerate()
        .filter(|(_, (k, _))| *k == kind)
        .map(|(i, _)| i)
        .collect()
}

fn is_drop(kind: Kind) -> bool {
    matches!(
        kind,
        Kind::DropView | Kind::DropTable | Kind::DropRoutine | Kind::DropSequence | Kind::DropType
    )
}

/// The order a restore needs, checked on the script itself.
fn assert_restore_order(script: &str, drop: bool) {
    let stmts = statements(script);
    let last_drop = stmts.iter().rposition(|(k, _)| is_drop(*k));
    let first_create = stmts
        .iter()
        .position(|(k, _)| !is_drop(*k) && *k != Kind::Set)
        .expect("something is created");
    if drop {
        let last_drop = last_drop.expect("drops present");
        assert!(
            last_drop < first_create,
            "every DROP comes first: {stmts:#?}"
        );
        // Views (and materialized views) before the tables they read.
        for view in [
            "sales.a_happy_names",
            "sales.happy_folks",
            "sales.mood_counts",
        ] {
            assert!(
                first(&stmts, Kind::DropView, view)
                    < first(&stmts, Kind::DropTable, "sales.people")
            );
        }
        // A view before the view it reads.
        assert!(
            first(&stmts, Kind::DropView, "sales.a_happy_names")
                < first(&stmts, Kind::DropView, "sales.happy_folks")
        );
        // A function returning a table's rows before that table; a trigger
        // function after the tables (their triggers call it).
        assert!(
            first(&stmts, Kind::DropRoutine, "sales.people_named")
                < first(&stmts, Kind::DropTable, "sales.people")
        );
        assert!(
            first(&stmts, Kind::DropTable, "sales.people")
                < first(&stmts, Kind::DropRoutine, "sales.touch_updated")
        );
        // Tables before their sequences and types.
        for table in all(&stmts, Kind::DropTable) {
            for after in all(&stmts, Kind::DropSequence)
                .into_iter()
                .chain(all(&stmts, Kind::DropType))
            {
                assert!(table < after, "{stmts:#?}");
            }
        }
        // Every dropped object is created again.
        for (kind, name) in stmts.iter().filter(|(k, _)| is_drop(*k)) {
            let create = match kind {
                Kind::DropView => Kind::CreateView,
                Kind::DropTable => Kind::CreateTable,
                Kind::DropRoutine => Kind::CreateRoutine,
                Kind::DropSequence => Kind::CreateSequence,
                _ => Kind::CreateType,
            };
            let short = name.rsplit('.').next().unwrap();
            assert!(
                stmts
                    .iter()
                    .any(|(k, n)| *k == create && (n == name || n.ends_with(short))),
                "{name} is dropped but never created: {stmts:#?}"
            );
        }
    } else {
        assert_eq!(last_drop, None, "no DROP without Drop objects: {stmts:#?}");
    }
    // Extensions, then types, then sequences, then tables.
    let extensions = all(&stmts, Kind::CreateExtension);
    assert_eq!(extensions.len(), 2, "{stmts:#?}");
    for ext in &extensions {
        for later in all(&stmts, Kind::CreateType)
            .into_iter()
            .chain(all(&stmts, Kind::CreateTable))
        {
            assert!(
                *ext < later,
                "extensions before types and tables: {stmts:#?}"
            );
        }
    }
    for ty in all(&stmts, Kind::CreateType) {
        for table in all(&stmts, Kind::CreateTable) {
            assert!(ty < table, "types before tables: {stmts:#?}");
        }
    }
    for seq in all(&stmts, Kind::CreateSequence) {
        for table in all(&stmts, Kind::CreateTable) {
            assert!(seq < table, "sequences before tables: {stmts:#?}");
        }
    }
    // The schema before anything in it.
    assert!(
        first(&stmts, Kind::CreateSchema, "sales") < first(&stmts, Kind::CreateType, "sales.mood")
    );
    // Views after the tables they read and after the views they read.
    assert!(
        first(&stmts, Kind::CreateTable, "sales.people")
            < first(&stmts, Kind::CreateView, "sales.happy_folks")
    );
    assert!(
        first(&stmts, Kind::CreateView, "sales.happy_folks")
            < first(&stmts, Kind::CreateView, "sales.a_happy_names")
    );
    // A function on a table's rows after the table; OWNED BY after its table.
    assert!(
        first(&stmts, Kind::CreateTable, "sales.people")
            < first(&stmts, Kind::CreateRoutine, "sales.people_named")
    );
    assert!(
        first(&stmts, Kind::CreateTable, "sales.tickets")
            < first(&stmts, Kind::OwnedBy, "sales.ticket_numbers")
    );
    // Rows after every CREATE; sequences set after the rows; the
    // materialized view filled after the rows.
    let last_create = stmts
        .iter()
        .rposition(|(k, _)| {
            matches!(
                k,
                Kind::CreateTable | Kind::CreateView | Kind::CreateRoutine | Kind::OwnedBy
            )
        })
        .unwrap();
    let inserts = all(&stmts, Kind::Insert);
    assert!(!inserts.is_empty());
    assert!(inserts.iter().all(|i| *i > last_create), "{stmts:#?}");
    let setvals = all(&stmts, Kind::Setval);
    assert!(!setvals.is_empty());
    assert!(
        setvals.iter().all(|s| *s > inserts[0]),
        "setval after the data: {stmts:#?}"
    );
    assert!(
        first(&stmts, Kind::Refresh, "sales.mood_counts") > *inserts.last().unwrap(),
        "{stmts:#?}"
    );
}

#[tokio::test]
async fn fresh_database_restore_order() {
    let (text, _) = dump(&DumpOptions::default()).await;
    assert_restore_order(&text, false);
    assert_golden(&text, "postgres_restore");
}

#[tokio::test]
async fn restore_over_an_earlier_copy_drops_dependents_first() {
    let (text, _) = dump(&with_drop()).await;
    assert_restore_order(&text, true);
    assert_golden(&text, "postgres_restore_drop");
}

/// Item 1: every installed extension but plpgsql, before the types and
/// tables that use it, never dropped.
#[tokio::test]
async fn extensions_are_created_before_types_and_never_dropped() {
    let (text, _) = dump(&with_drop()).await;
    assert!(
        text.contains(r#"CREATE EXTENSION IF NOT EXISTS "citext" WITH SCHEMA "public";"#),
        "{text}"
    );
    assert!(
        text.contains(r#"CREATE EXTENSION IF NOT EXISTS "pgcrypto" WITH SCHEMA "public";"#),
        "{text}"
    );
    assert!(!text.contains("DROP EXTENSION"), "{text}");
    assert!(!text.contains("plpgsql\""), "{text}");
}

/// Item 3: a table with no columns is created and its rows restored, and
/// with Drop ticked it is dropped only because it is created again.
#[tokio::test]
async fn zero_column_table_is_created_with_its_rows() {
    let (text, report) = dump(&with_drop()).await;
    assert!(
        text.contains(r#"CREATE TABLE "sales"."no_cols" ();"#),
        "{text}"
    );
    assert!(
        text.contains(r#"INSERT INTO "sales"."no_cols" SELECT FROM generate_series(1, 2);"#),
        "{text}"
    );
    assert!(!text.contains("No metadata found"), "{text}");
    assert!(!text.contains("SKIPPED"), "{text}");
    assert!(!text.contains("() VALUES"), "{text}");
    assert!(
        text.contains(r#"DROP TABLE IF EXISTS "sales"."no_cols";"#),
        "{text}"
    );
    let keys: Vec<&str> = report.warnings.iter().filter_map(|w| w.key()).collect();
    assert!(
        !keys.contains(&"services.dump.warnings.no_columns"),
        "{keys:?}"
    );
}

/// Item 4: a serial stays a serial, a column on its own renamed sequence
/// keeps it (created first, owned after), a real identity column stays
/// identity, and every sequence goes back to the source's value.
#[tokio::test]
async fn serial_and_identity_columns_keep_their_definitions_and_values() {
    let (text, _) = dump(&DumpOptions::default()).await;
    assert!(text.contains(r#""id" serial NOT NULL"#), "{text}");
    assert!(
        text.contains(r#""id" integer GENERATED BY DEFAULT AS IDENTITY NOT NULL"#),
        "{text}"
    );
    assert_eq!(text.matches("AS IDENTITY").count(), 1, "{text}");
    assert!(
        text.contains(r#"CREATE SEQUENCE IF NOT EXISTS "sales"."ticket_numbers" AS integer INCREMENT BY 10 MINVALUE 1 MAXVALUE 2147483647 START WITH 100 CACHE 1 NO CYCLE;"#),
        "{text}"
    );
    assert!(
        text.contains(r#""id" integer NOT NULL DEFAULT nextval('sales.ticket_numbers'::regclass)"#),
        "{text}"
    );
    assert!(
        text.contains(
            r#"ALTER SEQUENCE "sales"."ticket_numbers" OWNED BY "sales"."tickets"."id";"#
        ),
        "{text}"
    );
    assert!(
        !text.contains("defaults_only_id_seq\" AS"),
        "the serial makes its own sequence: {text}"
    );
    for setval in [
        r#"SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence('"sales"."defaults_only"', 'id'), 1, true);"#,
        r#"SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence('"sales"."people"', 'id'), 3, true);"#,
        r#"SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence('"sales"."tickets"', 'id'), 130, true);"#,
        r#"SELECT pg_catalog.setval('"sales"."shared_refs"', 7, true);"#,
    ] {
        assert!(text.contains(setval), "{setval} missing:\n{text}");
    }
    // Never used: a fresh sequence is already right.
    assert!(!text.contains(r#"setval('"sales"."unused_seq""#), "{text}");
    // The source's values replace the MAX() guess.
    assert!(!text.contains("COALESCE(MAX("), "{text}");
}

/// A data-only dump into an existing copy: rows (the zero-column table's
/// too), the source's sequence values, the materialized view refreshed,
/// and no structure.
#[tokio::test]
async fn data_only_dump_restores_rows_sequences_and_matviews() {
    let (text, _) = dump(&DumpOptions {
        content: DumpContent::DataOnly,
        ..DumpOptions::default()
    })
    .await;
    assert!(!text.contains("CREATE "), "{text}");
    assert!(
        text.contains(r#"INSERT INTO "sales"."no_cols" SELECT FROM generate_series(1, 2);"#),
        "{text}"
    );
    assert!(
        text.contains(r#"SELECT pg_catalog.setval('"sales"."shared_refs"', 7, true);"#),
        "{text}"
    );
    assert!(
        text.contains(r#"REFRESH MATERIALIZED VIEW "sales"."mood_counts";"#),
        "{text}"
    );
}

/// The order model catches the VM failure: a view's DROP just before its
/// CREATE, after its table's DROP.
#[test]
fn order_model_rejects_the_old_drop_layout() {
    let old = "DROP TABLE IF EXISTS \"sales\".\"people\";\nCREATE TABLE \"sales\".\"people\" (\n    \"id\" integer\n);\nDROP VIEW IF EXISTS \"sales\".\"happy_folks\";\nCREATE OR REPLACE VIEW sales.happy_folks AS\n SELECT 1;\n";
    let stmts = statements(old);
    let last_drop = stmts.iter().rposition(|(k, _)| is_drop(*k)).unwrap();
    let first_create = stmts
        .iter()
        .position(|(k, _)| !is_drop(*k) && *k != Kind::Set)
        .unwrap();
    assert!(last_drop > first_create);
    assert!(
        first(&stmts, Kind::DropView, "sales.happy_folks")
            > first(&stmts, Kind::DropTable, "sales.people")
    );
}
