//! Reads a live schema into a [`Baseline`]: plain reads of the engine's own
//! catalog, one after the other. A read that fails leaves its kinds unseen,
//! and a login that may not see everything is recorded as such, because in
//! most catalogs a missing right looks exactly like a missing object.

use std::collections::BTreeMap;
use std::sync::Arc;

use sqlly_core::{CellValue, ConnectionProfile};
use sqlly_lang::DisplayMessage;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use tokio_util::sync::CancellationToken;

use super::baseline::{Baseline, BaselineColumn, BaselineObject, Unseen};
use super::check::engine::{Family, Version};
use super::reason;
use crate::QueryExecutor;
use crate::identifier_quoting::quote_identifier;
use crate::row_editing::unescape_mysql_check_clause;
use crate::tool_read::{ReadError, ToolTable, read_table};

/// Rows one catalog read keeps. Past it the kind counts as not seen.
const ROW_CAP: usize = 200_000;

#[derive(Clone, Debug, Default)]
pub struct Scope {
    /// Only these schemas; empty for all.
    pub schemas: Vec<String>,
    pub ignore: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum CollectError {
    #[error("SQLly cannot read a schema baseline from {0}")]
    Unsupported(&'static str),
    /// The catalog reads would find nothing and call it a schema.
    #[error("no database is selected. Name one in the connection")]
    NoDatabase,
    /// A name that is not there would make a baseline that matches anything.
    #[error(
        "no object was found in the schema {0}, so no baseline was saved. Check its name and the rights of the login"
    )]
    EmptySchema(String),
    #[error(
        "SQLly saves no schema names for {engine}, so it cannot choose by schema. Leave out the schema filter ({schemas})"
    )]
    NoSchemas {
        engine: &'static str,
        schemas: String,
    },
    #[error(transparent)]
    Read(#[from] ReadError),
}

/// What the rows of a read are.
#[derive(Clone, Copy, PartialEq)]
enum Shape {
    /// `schema_name, table_name, object_name, kind, definition`.
    Objects,
    /// `schema_name, table_name, column_name, data_type, is_nullable,
    /// default_text, extra`, in column order. A table without columns has
    /// one row without a column name.
    Columns,
    /// A row for each index column.
    MySqlIndexes,
    /// A row for each foreign key column.
    MySqlKeys,
    /// A row for each source line.
    OracleSource,
}

struct Read {
    sql: String,
    shape: Shape,
    kinds: &'static [&'static str],
}

pub fn is_supported(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::Tds
            | ConnectionKind::PostgresWire
            | ConnectionKind::MySqlWire
            | ConnectionKind::SqliteFile
            | ConnectionKind::HranaHttp
            | ConnectionKind::DuckDbFile
            | ConnectionKind::ClickHouseHttp
            | ConnectionKind::OracleNet
    )
}

pub async fn collect(
    executor: Arc<dyn QueryExecutor>,
    profile: &ConnectionProfile,
    scope: &Scope,
    cancel: &CancellationToken,
) -> Result<Baseline, CollectError> {
    let db = profile.database_type;
    if !is_supported(db) {
        return Err(CollectError::Unsupported(db.display_name()));
    }
    let mut out = Baseline::empty(db);
    out.schemas = scope.schemas.clone();
    out.ignore = scope.ignore.clone();

    let run = |sql: String, cap: usize| {
        let executor = executor.clone();
        async move { read_table(executor, profile, &sql, cap, cancel).await }
    };
    let table = run(version_sql(db).to_string(), 1).await?;
    out.server_version = table.text(0, &["v"]);
    let version = out.server_version.as_deref().and_then(Version::parse);
    let maria = is_maria(db, out.server_version.as_deref());

    if db.connection_kind() == ConnectionKind::MySqlWire {
        let table = run(CURRENT_DATABASE.to_string(), 1).await?;
        if table.text(0, &["v"]).is_none_or(|name| name.is_empty()) {
            return Err(CollectError::NoDatabase);
        }
    }

    (out.complete, out.incomplete_reason) = match visibility_sql(db) {
        None if db.connection_kind() == ConnectionKind::PostgresWire
            && Family::of(db) != Family::Postgres =>
        {
            (
                false,
                reason::unknown_engine(db.display_name()).into_fallback(),
            )
        }
        None => (true, String::new()),
        Some(sql) => match run(sql.to_string(), 1).await {
            Ok(table) if table.integer(0, &["complete"]) == Some(1) => (true, String::new()),
            Ok(_) => (false, reason::limited(db).into_fallback()),
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled.into()),
            Err(e) => (
                false,
                reason::check_failed(reason::limited(db), &e.to_string()).into_fallback(),
            ),
        },
    };

    for (at, read) in reads(db, version, maria).into_iter().enumerate() {
        out.kinds.extend(read.kinds.iter().map(|k| k.to_string()));
        let unseen = |reason: String| {
            read.kinds.iter().map(move |kind| Unseen {
                kind: kind.to_string(),
                reason: reason.clone(),
            })
        };
        match run(read.sql, ROW_CAP).await {
            Ok(table) => {
                if table.truncated {
                    out.unseen.extend(unseen(
                        reason::too_many_rows(&ROW_CAP.to_string()).into_fallback(),
                    ));
                }
                out.objects.extend(objects(db, read.shape, &table));
            }
            Err(ReadError::Cancelled) => return Err(ReadError::Cancelled.into()),
            // The first read is the tables. Without them there is nothing
            // to compare with.
            Err(e) if at == 0 => return Err(e.into()),
            Err(e) => out.unseen.extend(unseen(e.to_string())),
        }
    }
    merge_tables(&mut out.objects);
    let in_scope = |object: &BaselineObject| {
        scope.schemas.is_empty()
            || object.schema.is_empty()
            || scope
                .schemas
                .iter()
                .any(|s| s.eq_ignore_ascii_case(&object.schema))
    };
    let mut kept = std::mem::take(&mut out.objects);
    kept.retain(|o| in_scope(o) && !out.is_ignored(o));
    out.objects = kept;
    out.sort();
    Ok(out)
}

/// The schemas `side` was limited to in which it has no object.
pub(super) fn empty_schemas(side: &Baseline) -> impl Iterator<Item = &str> {
    side.schemas
        .iter()
        .map(String::as_str)
        .filter(move |schema| {
            !side
                .objects
                .iter()
                .any(|o| o.schema.eq_ignore_ascii_case(schema))
        })
}

/// Whether objects are read with the name of their schema. Without it a filter
/// by schema would choose nothing.
pub fn has_schemas(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::PostgresWire | ConnectionKind::Tds | ConnectionKind::DuckDbFile
    )
}

/// Called before a baseline is saved. A later check does not refuse: a schema
/// that is gone by then is a drift.
pub fn refuse_empty_schemas(found: &Baseline) -> Result<(), CollectError> {
    if !found.schemas.is_empty() && !has_schemas(found.engine) {
        return Err(CollectError::NoSchemas {
            engine: found.engine.display_name(),
            schemas: found.schemas.join(", "),
        });
    }
    let empty: Vec<&str> = empty_schemas(found).collect();
    if empty.is_empty() {
        Ok(())
    } else {
        Err(CollectError::EmptySchema(empty.join(", ")))
    }
}

/// SQLite, DuckDB and ClickHouse give a table twice: its stored statement and
/// its columns.
fn merge_tables(objects: &mut Vec<BaselineObject>) {
    let mut tables: BTreeMap<(String, String), BaselineObject> = BTreeMap::new();
    let mut others = Vec::new();
    for object in objects.drain(..) {
        if object.kind != "TABLE" {
            others.push(object);
            continue;
        }
        let kept = tables
            .entry((object.schema.clone(), object.name.clone()))
            .or_insert_with(|| BaselineObject {
                columns: Vec::new(),
                definition: Vec::new(),
                ..object.clone()
            });
        kept.columns.extend(object.columns);
        if !object.definition.is_empty() {
            kept.definition = object.definition;
        }
    }
    objects.extend(tables.into_values());
    objects.extend(others);
}

fn objects(db: DatabaseType, shape: Shape, table: &ToolTable) -> Vec<BaselineObject> {
    let text = |row, name: &str| table.text(row, &[name]).unwrap_or_default();
    let mut out: Vec<BaselineObject> = Vec::new();
    for row in 0..table.rows.len() {
        let base = BaselineObject {
            schema: text(row, "schema_name"),
            table: text(row, "table_name"),
            name: text(row, "object_name"),
            kind: text(row, "kind"),
            ..BaselineObject::default()
        };
        match shape {
            Shape::Objects => {
                let mut definition = text(row, "definition").replace("\r\n", "\n");
                // MySQL gives a check with its quotes escaped.
                if let Some(clause) = table.text(row, &["check_clause"]) {
                    definition.push_str(&unescape_mysql_check_clause(&clause));
                    definition.push_str(&text(row, "tail"));
                }
                let mut object = base;
                object.unreadable = definition.is_empty();
                object.set_text(&definition);
                out.push(object);
            }
            Shape::OracleSource => {
                // Indentation stays; only the line end goes.
                let line = match table.cell(row, &["definition"]) {
                    Some(CellValue::String(line)) => line.trim_end().to_string(),
                    _ => String::new(),
                };
                match out.last_mut() {
                    Some(open) if open.key() == base.key() => open.definition.push(line),
                    _ => out.push(BaselineObject {
                        definition: vec![format!("CREATE OR REPLACE {line}")],
                        ..base
                    }),
                }
            }
            Shape::Columns => {
                let mut column = table
                    .text(row, &["column_name"])
                    .map(|name| BaselineColumn {
                        name,
                        data_type: text(row, "data_type"),
                        nullable: !text(row, "is_nullable").starts_with(['N', 'n', '0']),
                        default: table.text(row, &["default_text"]),
                        extra: text(row, "extra"),
                        default_name: table.text(row, &["default_name"]),
                    });
                if let Some(column) = &mut column {
                    oracle_clauses(column);
                }
                let same = out
                    .last()
                    .is_some_and(|t| t.schema == base.schema && t.name == base.table);
                if !same {
                    out.push(BaselineObject {
                        kind: "TABLE".into(),
                        name: base.table,
                        schema: base.schema,
                        default_collation: text(row, "table_collation"),
                        ..BaselineObject::default()
                    });
                }
                if let Some(open) = out.last_mut() {
                    open.columns.extend(column);
                }
            }
            Shape::MySqlIndexes | Shape::MySqlKeys => {
                let part = match shape {
                    Shape::MySqlIndexes => match table.text(row, &["column_name"]) {
                        Some(column) => {
                            let mut part = quote_identifier(db, &column);
                            if let Some(length) = table.text(row, &["sub_part"]) {
                                part.push_str(&format!("({length})"));
                            }
                            if text(row, "direction") == "D" {
                                part.push_str(" DESC");
                            }
                            part
                        }
                        // An index on an expression has no column.
                        None => "(expression)".into(),
                    },
                    _ => quote_identifier(db, &text(row, "column_name")),
                };
                let target = quote_identifier(db, &text(row, "ref_column"));
                match out.last_mut() {
                    // The parts wait in `definition` until all are here.
                    Some(open) if open.key() == base.key() => {
                        open.definition[1].push_str(&format!(", {part}"));
                        open.definition[3].push_str(&format!(", {target}"));
                    }
                    _ => out.push(BaselineObject {
                        definition: vec![
                            text(row, "definition"),
                            part,
                            text(row, "middle"),
                            target,
                            text(row, "tail"),
                        ],
                        ..base
                    }),
                }
            }
        }
    }
    if matches!(shape, Shape::MySqlIndexes | Shape::MySqlKeys) {
        for object in &mut out {
            // An index refers to no other columns.
            if shape == Shape::MySqlIndexes {
                object.definition[3].clear();
            }
            let mut text = object.definition.concat();
            if object.definition[1].contains("(expression)") {
                text = format!("-- {text}");
            }
            object.set_text(&text);
        }
    }
    if shape == Shape::OracleSource {
        for object in &mut out {
            while object.definition.last().is_some_and(String::is_empty) {
                object.definition.pop();
            }
        }
    }
    out
}

/// Oracle keeps the expression of a virtual column and the sequence of an
/// identity column where the default is, in a type its `CASE` cannot read.
fn oracle_clauses(column: &mut BaselineColumn) {
    match column.extra.as_str() {
        "GENERATED AS IDENTITY" => column.default = None,
        "GENERATED VIRTUAL" => {
            if let Some(expression) = column.default.take() {
                column.extra = format!("GENERATED ALWAYS AS ({expression}) VIRTUAL");
            }
        }
        _ => {}
    }
}

fn version_sql(db: DatabaseType) -> &'static str {
    match db.connection_kind() {
        ConnectionKind::Tds => {
            "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(100)) AS v"
        }
        ConnectionKind::PostgresWire => "SELECT current_setting('server_version') AS v",
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => "SELECT sqlite_version() AS v",
        ConnectionKind::OracleNet => "SELECT MAX(version) AS \"v\" FROM product_component_version",
        _ => "SELECT version() AS v",
    }
}

/// NULL for a MySQL connection without a database.
const CURRENT_DATABASE: &str = "SELECT DATABASE() AS v";

/// A read whose `complete` is 1 when the login sees every object. `None`
/// where the catalog hides nothing.
fn visibility_sql(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        // A DENY on a schema or an object hides it although the database-wide
        // right is there; nothing is denied to dbo.
        ConnectionKind::Tds => Some(
            "SELECT CASE WHEN HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DEFINITION') = 1 AND (USER_ID() = 1 OR NOT EXISTS (SELECT 1 FROM sys.database_permissions p WHERE p.state = 'D' AND p.class <> 0 AND p.permission_name IN ('VIEW DEFINITION', 'CONTROL') AND (p.grantee_principal_id = USER_ID() OR IS_MEMBER(USER_NAME(p.grantee_principal_id)) = 1))) THEN 1 ELSE 0 END AS complete",
        ),
        // SELECT shows tables and views, TRIGGER their triggers, EXECUTE the
        // routines, SHOW VIEW the text of views.
        ConnectionKind::MySqlWire => Some(
            "SELECT CASE WHEN COUNT(DISTINCT p.privilege_type) = 4 THEN 1 ELSE 0 END AS complete FROM (SELECT grantee, privilege_type FROM information_schema.user_privileges UNION ALL SELECT grantee, privilege_type FROM information_schema.schema_privileges WHERE table_schema = DATABASE()) p WHERE p.privilege_type IN ('SELECT', 'TRIGGER', 'EXECUTE', 'SHOW VIEW') AND p.grantee = CONCAT('''', SUBSTRING_INDEX(CURRENT_USER(), '@', 1), '''@''', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '''')",
        ),
        ConnectionKind::ClickHouseHttp => Some(
            "SELECT if(countIf(database IS NULL AND is_partial_revoke = 0 AND access_type IN ('ALL', 'SHOW', 'SELECT')) > 0 AND countIf(is_partial_revoke = 1) = 0, 1, 0) AS complete FROM system.grants WHERE user_name = currentUser()",
        ),
        ConnectionKind::OracleNet => Some(
            "SELECT CASE WHEN SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') = SYS_CONTEXT('USERENV', 'SESSION_USER') THEN 1 ELSE 0 END AS \"complete\" FROM dual",
        ),
        _ => None,
    }
}

/// What this engine has and no read looks at, for a person who relies on "in
/// sync".
pub fn never_read(db: DatabaseType) -> DisplayMessage {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => DisplayMessage::new(
            "workbench.drift.never_postgres",
            "sequences, domains, composite types, rules, extensions, row security policies, foreign tables, partitions, rights and comments",
        ),
        ConnectionKind::Tds => DisplayMessage::new(
            "workbench.drift.never_sql_server",
            "sequences, synonyms, user-defined types, CLR objects, database triggers, index options, the columns of columnstore indexes, indexes on views, column masks, SPARSE, XML schema collections, rights and extended properties",
        ),
        ConnectionKind::MySqlWire => DisplayMessage::new(
            "workbench.drift.never_mysql",
            "events, routine parameters, table engines and options, the definer of views, routines and triggers, index types and visibility, rights and comments",
        ),
        ConnectionKind::OracleNet => DisplayMessage::new(
            "workbench.drift.never_oracle",
            "indexes, sequences, synonyms, materialized views, the column names given to a view, storage, rights and comments",
        ),
        ConnectionKind::ClickHouseHttp => DisplayMessage::new(
            "workbench.drift.never_clickhouse",
            "column codecs and column TTL, functions, projections, rights and comments",
        ),
        ConnectionKind::DuckDbFile => DisplayMessage::new(
            "workbench.drift.never_duckdb",
            "sequences, macros, types and comments",
        ),
        _ => DisplayMessage::new(
            "workbench.drift.never_sqlite",
            "pragmas and attached databases",
        ),
    }
}

/// Written behind the definition of a trigger, constraint or index that is
/// there but switched off or not valid.
pub(super) const NOT_IN_EFFECT: &str = "/* not in effect */";
/// Behind a SQL Server constraint that was added or switched on without
/// looking at the rows that were there.
pub(super) const NOT_TRUSTED: &str = "/* rows not checked */";

const TABLES: &[&str] = &["TABLE"];
const PG_USER_SCHEMAS: &str =
    "n.nspname NOT LIKE 'pg\\_%' AND n.nspname NOT IN ('information_schema', 'crdb_internal')";

/// MariaDB also answers on a connection saved as MySQL or Amazon RDS.
fn is_maria(db: DatabaseType, version: Option<&str>) -> bool {
    db == DatabaseType::MariaDb
        || version.is_some_and(|text| text.to_ascii_lowercase().contains("mariadb"))
}

fn reads(db: DatabaseType, version: Option<Version>, maria: bool) -> Vec<Read> {
    match db.connection_kind() {
        ConnectionKind::PostgresWire => postgres(version.map_or(0, |v| v.major), db),
        ConnectionKind::Tds => sql_server(),
        ConnectionKind::MySqlWire => mysql(version, maria),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => sqlite(),
        ConnectionKind::DuckDbFile => duckdb(),
        ConnectionKind::ClickHouseHttp => clickhouse(),
        ConnectionKind::OracleNet => oracle(),
        _ => Vec::new(),
    }
}

fn read(shape: Shape, kinds: &'static [&'static str], sql: impl Into<String>) -> Read {
    Read {
        sql: sql.into(),
        shape,
        kinds,
    }
}

fn postgres(major: u32, db: DatabaseType) -> Vec<Read> {
    let real = Family::of(db) == Family::Postgres;
    // Objects an extension brought are the extension's business.
    let own = |catalog: &str, oid: &str| {
        if !real {
            return "1 = 1".to_string();
        }
        format!(
            "NOT EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = '{catalog}'::regclass AND x.objid = {oid} AND x.deptype = 'e')"
        )
    };
    let own_class = own("pg_class", "c.oid");
    let part = if major >= 10 && real {
        " AND NOT c.relispartition"
    } else {
        ""
    };
    // A foreign key to a partitioned table has one more row for each partition.
    let own_key = if major >= 11 && real {
        " AND k.conparentid = 0"
    } else {
        ""
    };
    let identity = if major >= 10 {
        "CASE a.attidentity WHEN 'a' THEN 'GENERATED ALWAYS AS IDENTITY' WHEN 'd' THEN 'GENERATED BY DEFAULT AS IDENTITY' ELSE '' END"
    } else {
        "''"
    };
    let (default, extra) = if major >= 12 {
        (
            "CASE WHEN a.attgenerated = '' THEN pg_get_expr(d.adbin, d.adrelid) END",
            format!(
                "CASE a.attgenerated WHEN 's' THEN 'GENERATED ALWAYS AS (' || pg_get_expr(d.adbin, d.adrelid) || ') STORED' WHEN 'v' THEN 'GENERATED ALWAYS AS (' || pg_get_expr(d.adbin, d.adrelid) || ') VIRTUAL' ELSE {identity} END"
            ),
        )
    } else {
        ("pg_get_expr(d.adbin, d.adrelid)", identity.to_string())
    };
    let routine_kind = if major >= 11 {
        "CASE p.prokind WHEN 'p' THEN 'PROCEDURE' ELSE 'FUNCTION' END"
    } else {
        "'FUNCTION'"
    };
    let on_table = "quote_ident(n.nspname) || '.' || quote_ident(c.relname)";
    // A collation of its own changes sorting and uniqueness.
    let collation = if real {
        " || COALESCE((SELECT ' COLLATE ' || quote_ident(ln.nspname) || '.' || quote_ident(l.collname) FROM pg_collation l JOIN pg_namespace ln ON ln.oid = l.collnamespace JOIN pg_type y ON y.oid = a.atttypid WHERE l.oid = a.attcollation AND a.attcollation <> y.typcollation), '')"
    } else {
        ""
    };
    let unless = |in_effect: &str| {
        if real {
            format!(" || CASE WHEN {in_effect} THEN '' ELSE ' {NOT_IN_EFFECT}' END")
        } else {
            String::new()
        }
    };
    let (index_state, trigger_state) = (unless("x.indisvalid"), unless("t.tgenabled <> 'D'"));
    let mut out = vec![
        read(
            Shape::Columns,
            TABLES,
            format!(
                "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, a.attname::text AS column_name, format_type(a.atttypid, a.atttypmod)::text{collation} AS data_type, CASE WHEN a.attnotnull THEN 'NO' ELSE 'YES' END AS is_nullable, {default}::text AS default_text, {extra}::text AS extra FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE c.relkind IN ('r', 'p'){part} AND {PG_USER_SCHEMAS} AND {own_class} ORDER BY 1, 2, a.attnum"
            ),
        ),
        read(
            Shape::Objects,
            &[
                "PRIMARY KEY",
                "UNIQUE CONSTRAINT",
                "FOREIGN KEY",
                "CHECK CONSTRAINT",
                "EXCLUSION CONSTRAINT",
            ],
            format!(
                "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, k.conname::text AS object_name, CASE k.contype WHEN 'p' THEN 'PRIMARY KEY' WHEN 'u' THEN 'UNIQUE CONSTRAINT' WHEN 'f' THEN 'FOREIGN KEY' WHEN 'c' THEN 'CHECK CONSTRAINT' ELSE 'EXCLUSION CONSTRAINT' END AS kind, 'ALTER TABLE ' || {on_table} || ' ADD CONSTRAINT ' || quote_ident(k.conname) || ' ' || pg_get_constraintdef(k.oid) AS definition FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE k.contype IN ('p', 'u', 'f', 'c', 'x') AND c.relkind IN ('r', 'p'){part}{own_key} AND {PG_USER_SCHEMAS} AND {own_class} ORDER BY 1, 2, 3"
            ),
        ),
        read(
            Shape::Objects,
            &["INDEX"],
            format!(
                "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, i.relname::text AS object_name, 'INDEX' AS kind, pg_get_indexdef(i.oid){index_state} AS definition FROM pg_index x JOIN pg_class c ON c.oid = x.indrelid JOIN pg_class i ON i.oid = x.indexrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('r', 'p', 'm'){part} AND NOT EXISTS (SELECT 1 FROM pg_constraint k WHERE k.conindid = x.indexrelid AND k.contype IN ('p', 'u', 'x')) AND {PG_USER_SCHEMAS} AND {own_class} ORDER BY 1, 2, 3"
            ),
        ),
        read(
            Shape::Objects,
            &["VIEW", "MATERIALIZED VIEW"],
            format!(
                "SELECT n.nspname::text AS schema_name, c.relname::text AS object_name, CASE c.relkind WHEN 'v' THEN 'VIEW' ELSE 'MATERIALIZED VIEW' END AS kind, CASE c.relkind WHEN 'v' THEN 'CREATE OR REPLACE VIEW ' ELSE 'CREATE MATERIALIZED VIEW ' END || {on_table} || CASE WHEN c.reloptions IS NULL THEN '' ELSE ' WITH (' || array_to_string(c.reloptions, ', ') || ')' END || ' AS ' || pg_get_viewdef(c.oid, true) AS definition FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind IN ('v', 'm') AND {PG_USER_SCHEMAS} AND {own_class} ORDER BY 1, 2"
            ),
        ),
        read(
            Shape::Objects,
            &["FUNCTION", "PROCEDURE"],
            format!(
                "SELECT n.nspname::text AS schema_name, p.proname || '(' || pg_get_function_identity_arguments(p.oid) || ')' AS object_name, {routine_kind} AS kind, pg_get_functiondef(p.oid) AS definition FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace WHERE NOT EXISTS (SELECT 1 FROM pg_aggregate g WHERE g.aggfnoid = p.oid) AND {PG_USER_SCHEMAS} AND {} ORDER BY 1, 2",
                own("pg_proc", "p.oid")
            ),
        ),
        read(
            Shape::Objects,
            &["TRIGGER"],
            format!(
                "SELECT n.nspname::text AS schema_name, c.relname::text AS table_name, t.tgname::text AS object_name, 'TRIGGER' AS kind, pg_get_triggerdef(t.oid){trigger_state} AS definition FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace WHERE NOT t.tgisinternal{part} AND {PG_USER_SCHEMAS} AND {own_class} ORDER BY 1, 2, 3"
            ),
        ),
        read(
            Shape::Objects,
            &["TYPE"],
            format!(
                "SELECT n.nspname::text AS schema_name, t.typname::text AS object_name, 'TYPE' AS kind, 'CREATE TYPE ' || quote_ident(n.nspname) || '.' || quote_ident(t.typname) || ' AS ENUM (' || string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) || ')' AS definition FROM pg_type t JOIN pg_enum e ON e.enumtypid = t.oid JOIN pg_namespace n ON n.oid = t.typnamespace WHERE {PG_USER_SCHEMAS} AND {} GROUP BY n.nspname, t.typname ORDER BY 1, 2",
                own("pg_type", "t.oid")
            ),
        ),
    ];
    if major >= 10 && real {
        out.push(read(
            Shape::Objects,
            TABLES,
            format!(
                "SELECT n.nspname::text AS schema_name, c.relname::text AS object_name, 'TABLE' AS kind, '{PARTITION_BY}' || pg_get_partkeydef(c.oid) AS definition FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE c.relkind = 'p'{part} AND {PG_USER_SCHEMAS} AND {own_class} ORDER BY 1, 2"
            ),
        ));
    }
    out
}

/// How the definition of a partitioned PostgreSQL table begins.
pub(super) const PARTITION_BY: &str = "-- PARTITION BY ";

fn sql_server() -> Vec<Read> {
    let on_table = "QUOTENAME(s.name), '.', QUOTENAME(t.name)";
    // The columns of an index, `kind` 0 for keys and 1 for included ones.
    // A partitioning column that is no key has the key ordinal 0.
    let index_columns = |object: &str, index: &str, included: u8| {
        let keys = if included == 0 {
            " AND ic.key_ordinal > 0"
        } else {
            ""
        };
        format!(
            "(SELECT STRING_AGG(CAST(CONCAT(QUOTENAME(c.name), CASE WHEN ic.is_descending_key = 1 THEN ' DESC' ELSE '' END) AS nvarchar(max)), ', ') WITHIN GROUP (ORDER BY ic.key_ordinal, ic.index_column_id) FROM sys.index_columns ic JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id WHERE ic.object_id = {object} AND ic.index_id = {index} AND ic.is_included_column = {included}{keys})"
        )
    };
    let key_columns = |side: &str| {
        format!(
            "(SELECT STRING_AGG(CAST(QUOTENAME(c.name) AS nvarchar(max)), ', ') WITHIN GROUP (ORDER BY f.constraint_column_id) FROM sys.foreign_key_columns f JOIN sys.columns c ON c.object_id = f.{side}_object_id AND c.column_id = f.{side}_column_id WHERE f.constraint_object_id = k.object_id)"
        )
    };
    // A name the server made up differs between databases, so such a
    // constraint goes by what it covers.
    let named = |alias: &str, covers: &str| {
        (
            format!(
                "CASE WHEN {alias}.is_system_named = 1 THEN CONCAT('(', {covers}, ')') ELSE {alias}.name END"
            ),
            format!(
                "CASE WHEN {alias}.is_system_named = 1 THEN '' ELSE CONCAT('CONSTRAINT ', QUOTENAME({alias}.name), ' ') END"
            ),
        )
    };
    let key_cols = index_columns("k.parent_object_id", "k.unique_index_id", 0);
    let (key_name, key_clause) = named("k", &key_cols);
    let (own, referenced) = (key_columns("parent"), key_columns("referenced"));
    let (fk_name, fk_clause) = named("k", &own);
    let (check_name, check_clause) = named("k", "k.definition");
    let (index_keys, index_included) = (
        index_columns("i.object_id", "i.index_id", 0),
        index_columns("i.object_id", "i.index_id", 1),
    );
    let rule = |column: &str, words: &str| {
        format!(
            "CASE WHEN k.{column} = 0 THEN '' ELSE CONCAT(' ON {words} ', REPLACE(k.{column}_desc COLLATE DATABASE_DEFAULT, '_', ' ')) END"
        )
    };
    let disabled =
        |column: &str| format!("CASE WHEN {column} = 1 THEN ' {NOT_IN_EFFECT}' ELSE '' END");
    let index_state = disabled("i.is_disabled");
    let key_state = format!(
        "CASE WHEN k.is_disabled = 1 THEN ' {NOT_IN_EFFECT}' WHEN k.is_not_trusted = 1 THEN ' {NOT_TRUSTED}' ELSE '' END"
    );
    let (on_delete, on_update) = (
        rule("delete_referential_action", "DELETE"),
        rule("update_referential_action", "UPDATE"),
    );
    vec![
        read(
            Shape::Columns,
            TABLES,
            "SELECT s.name AS schema_name, t.name AS table_name, c.name AS column_name, \
             CONCAT(CASE WHEN ty.is_user_defined = 1 THEN CONCAT(QUOTENAME(SCHEMA_NAME(ty.schema_id)), '.', QUOTENAME(ty.name)) \
             WHEN ty.name IN ('varchar', 'char', 'varbinary', 'binary') THEN CONCAT(ty.name, '(', CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length AS varchar(10)) END, ')') \
             WHEN ty.name IN ('nvarchar', 'nchar') THEN CONCAT(ty.name, '(', CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length / 2 AS varchar(10)) END, ')') \
             WHEN ty.name IN ('decimal', 'numeric') THEN CONCAT(ty.name, '(', c.precision, ',', c.scale, ')') \
             WHEN ty.name IN ('datetime2', 'time', 'datetimeoffset') THEN CONCAT(ty.name, '(', c.scale, ')') \
             ELSE ty.name END, \
             CASE WHEN ty.is_user_defined = 0 AND c.collation_name COLLATE DATABASE_DEFAULT <> CAST(DATABASEPROPERTYEX(DB_NAME(), 'Collation') AS nvarchar(128)) COLLATE DATABASE_DEFAULT THEN CONCAT(' COLLATE ', c.collation_name) ELSE '' END) AS data_type, \
             CASE WHEN c.is_nullable = 1 THEN 'YES' ELSE 'NO' END AS is_nullable, \
             d.definition AS default_text, \
             CASE WHEN cc.definition IS NOT NULL THEN CONCAT('AS ', cc.definition, CASE WHEN cc.is_persisted = 1 THEN ' PERSISTED' ELSE '' END) \
             WHEN id.column_id IS NOT NULL THEN CONCAT('IDENTITY(', CAST(id.seed_value AS varchar(40)), ',', CAST(id.increment_value AS varchar(40)), ')') ELSE '' END AS extra, \
             d.name AS default_name \
             FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
             LEFT JOIN sys.columns c ON c.object_id = t.object_id \
             LEFT JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
             LEFT JOIN sys.default_constraints d ON d.object_id = c.default_object_id \
             LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id \
             LEFT JOIN sys.identity_columns id ON id.object_id = c.object_id AND id.column_id = c.column_id \
             WHERE t.is_ms_shipped = 0 ORDER BY s.name, t.name, c.column_id",
        ),
        read(
            Shape::Objects,
            &["VIEW", "TRIGGER", "PROCEDURE", "FUNCTION"],
            format!(
                "SELECT s.name AS schema_name, CASE WHEN o.type = 'TR' THEN OBJECT_NAME(o.parent_object_id) END AS table_name, o.name AS object_name, \
             CASE o.type WHEN 'V' THEN 'VIEW' WHEN 'TR' THEN 'TRIGGER' WHEN 'P' THEN 'PROCEDURE' ELSE 'FUNCTION' END AS kind, CASE WHEN m.definition IS NOT NULL AND OBJECTPROPERTY(o.object_id, 'ExecIsTriggerDisabled') = 1 THEN CONCAT(m.definition, CHAR(10), '{NOT_IN_EFFECT}') ELSE m.definition END AS definition \
             FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id JOIN sys.sql_modules m ON m.object_id = o.object_id \
             WHERE o.is_ms_shipped = 0 AND o.type IN ('V', 'TR', 'P', 'FN', 'IF', 'TF') ORDER BY s.name, o.name"
            ),
        ),
        read(
            Shape::Objects,
            &["INDEX"],
            format!(
                "SELECT s.name AS schema_name, t.name AS table_name, i.name AS object_name, 'INDEX' AS kind, \
                 CASE WHEN i.type IN (1, 2) THEN CONCAT('CREATE ', CASE WHEN i.is_unique = 1 THEN 'UNIQUE ' ELSE '' END, i.type_desc COLLATE DATABASE_DEFAULT, ' INDEX ', QUOTENAME(i.name), ' ON ', {on_table}, ' (', {index_keys}, ')', CASE WHEN {index_included} IS NULL THEN '' ELSE CONCAT(' INCLUDE (', {index_included}, ')') END, CASE WHEN i.filter_definition IS NULL THEN '' ELSE CONCAT(' WHERE ', i.filter_definition) END) \
                 ELSE CONCAT('-- ', i.type_desc COLLATE DATABASE_DEFAULT, ' INDEX ', QUOTENAME(i.name), ' ON ', {on_table}) END + {index_state} AS definition \
                 FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 WHERE i.type > 0 AND i.is_primary_key = 0 AND i.is_unique_constraint = 0 AND t.is_ms_shipped = 0 ORDER BY s.name, t.name, i.name"
            ),
        ),
        read(
            Shape::Objects,
            &["PRIMARY KEY", "UNIQUE CONSTRAINT"],
            format!(
                "SELECT s.name AS schema_name, t.name AS table_name, {key_name} AS object_name, CASE k.type WHEN 'PK' THEN 'PRIMARY KEY' ELSE 'UNIQUE CONSTRAINT' END AS kind, \
                 CONCAT('ALTER TABLE ', {on_table}, ' ADD ', {key_clause}, CASE k.type WHEN 'PK' THEN 'PRIMARY KEY ' ELSE 'UNIQUE ' END, CASE WHEN i.type = 1 THEN 'CLUSTERED' ELSE 'NONCLUSTERED' END, ' (', {key_cols}, ')') AS definition \
                 FROM sys.key_constraints k JOIN sys.tables t ON t.object_id = k.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.indexes i ON i.object_id = k.parent_object_id AND i.index_id = k.unique_index_id WHERE t.is_ms_shipped = 0 ORDER BY 1, 2, 3"
            ),
        ),
        read(
            Shape::Objects,
            &["FOREIGN KEY"],
            format!(
                "SELECT s.name AS schema_name, t.name AS table_name, {fk_name} AS object_name, 'FOREIGN KEY' AS kind, \
                 CONCAT('ALTER TABLE ', {on_table}, ' ADD ', {fk_clause}, 'FOREIGN KEY (', {own}, ') REFERENCES ', QUOTENAME(rs.name), '.', QUOTENAME(r.name), ' (', {referenced}, ')', {on_delete}, {on_update}, {key_state}) AS definition \
                 FROM sys.foreign_keys k JOIN sys.tables t ON t.object_id = k.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.tables r ON r.object_id = k.referenced_object_id JOIN sys.schemas rs ON rs.schema_id = r.schema_id WHERE t.is_ms_shipped = 0 ORDER BY 1, 2, 3"
            ),
        ),
        read(
            Shape::Objects,
            &["CHECK CONSTRAINT"],
            format!(
                "SELECT s.name AS schema_name, t.name AS table_name, {check_name} AS object_name, 'CHECK CONSTRAINT' AS kind, \
                 CONCAT('ALTER TABLE ', {on_table}, ' ADD ', {check_clause}, 'CHECK ', k.definition, {key_state}) AS definition \
                 FROM sys.check_constraints k JOIN sys.tables t ON t.object_id = k.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id WHERE t.is_ms_shipped = 0 ORDER BY 1, 2, 3"
            ),
        ),
    ]
}

fn mysql(version: Option<Version>, maria: bool) -> Vec<Read> {
    let since = |mysql: Version, mariadb: Version| {
        version.is_some_and(|v| v >= if maria { mariadb } else { mysql })
    };
    let quoted = |name: &str| format!("CONCAT('`', REPLACE({name}, '`', '``'), '`')");
    // MariaDB (10.2.7 and later) gives a default as SQL, MySQL as the bare
    // value unless it is an expression.
    let default = if maria && version.is_some_and(|v| v >= Version::new(10, 2, 7)) {
        "NULLIF(c.column_default, 'NULL')"
    } else {
        "CASE WHEN c.column_default IS NULL THEN NULL WHEN c.extra LIKE '%DEFAULT_GENERATED%' AND c.column_default NOT LIKE 'CURRENT_TIMESTAMP%' THEN CONCAT('(', c.column_default, ')') WHEN c.column_default LIKE 'CURRENT_TIMESTAMP%' OR c.data_type IN ('tinyint', 'smallint', 'mediumint', 'int', 'bigint', 'decimal', 'float', 'double', 'bit') THEN c.column_default ELSE QUOTE(c.column_default) END"
    };
    let mut out = vec![
        read(
            Shape::Columns,
            TABLES,
            format!(
                "SELECT t.table_name AS table_name, t.table_collation AS table_collation, c.column_name AS column_name, CASE WHEN c.collation_name IS NULL THEN c.column_type ELSE CONCAT(c.column_type, ' CHARACTER SET ', c.character_set_name, ' COLLATE ', c.collation_name) END AS data_type, c.is_nullable AS is_nullable, {default} AS default_text, \
                 TRIM(CASE WHEN COALESCE(c.generation_expression, '') <> '' THEN CONCAT('GENERATED ALWAYS AS (', c.generation_expression, ') ', CASE WHEN c.extra LIKE '%STORED%' OR c.extra LIKE '%PERSISTENT%' THEN 'STORED' ELSE 'VIRTUAL' END) \
                 ELSE REPLACE(c.extra, 'DEFAULT_GENERATED', '') END) AS extra \
                 FROM information_schema.tables t LEFT JOIN information_schema.columns c ON c.table_schema = t.table_schema AND c.table_name = t.table_name \
                 WHERE t.table_schema = DATABASE() AND t.table_type = 'BASE TABLE' ORDER BY t.table_name, c.ordinal_position"
            ),
        ),
        read(
            Shape::MySqlIndexes,
            &["PRIMARY KEY", "INDEX"],
            format!(
                "SELECT s.table_name AS table_name, s.index_name AS object_name, CASE WHEN s.index_name = 'PRIMARY' THEN 'PRIMARY KEY' ELSE 'INDEX' END AS kind, \
                 CASE WHEN s.index_name = 'PRIMARY' THEN CONCAT('ALTER TABLE ', {table}, ' ADD PRIMARY KEY (') \
                 ELSE CONCAT('CREATE ', CASE WHEN s.index_type IN ('FULLTEXT', 'SPATIAL') THEN CONCAT(s.index_type, ' ') WHEN s.non_unique = 0 THEN 'UNIQUE ' ELSE '' END, 'INDEX ', {index}, ' ON ', {table}, ' (') END AS definition, ')' AS middle, \
                 s.column_name AS column_name, s.sub_part AS sub_part, s.collation AS direction \
                 FROM information_schema.statistics s WHERE s.table_schema = DATABASE() ORDER BY s.table_name, s.index_name, s.seq_in_index",
                table = quoted("s.table_name"),
                index = quoted("s.index_name"),
            ),
        ),
        read(
            Shape::MySqlKeys,
            &["FOREIGN KEY"],
            format!(
                "SELECT k.table_name AS table_name, k.constraint_name AS object_name, 'FOREIGN KEY' AS kind, \
                 CONCAT('ALTER TABLE ', {table}, ' ADD CONSTRAINT ', {name}, ' FOREIGN KEY (') AS definition, \
                 CONCAT(') REFERENCES ', CASE WHEN k.referenced_table_schema = DATABASE() THEN '' ELSE CONCAT({other}, '.') END, {target}, ' (') AS middle, CONCAT(') ON DELETE ', r.delete_rule, ' ON UPDATE ', r.update_rule) AS tail, \
                 k.column_name AS column_name, k.referenced_column_name AS ref_column \
                 FROM information_schema.key_column_usage k JOIN information_schema.referential_constraints r ON r.constraint_schema = k.constraint_schema AND r.constraint_name = k.constraint_name AND r.table_name = k.table_name \
                 WHERE k.table_schema = DATABASE() AND k.referenced_table_name IS NOT NULL ORDER BY k.table_name, k.constraint_name, k.ordinal_position",
                table = quoted("k.table_name"),
                name = quoted("k.constraint_name"),
                other = quoted("k.referenced_table_schema"),
                target = quoted("k.referenced_table_name"),
            ),
        ),
        // The server writes the database's name before every table of a
        // view; without it the text is the same in every copy.
        read(
            Shape::Objects,
            &["VIEW"],
            format!(
                "SELECT v.table_name AS object_name, 'VIEW' AS kind, CASE WHEN COALESCE(v.view_definition, '') = '' THEN NULL ELSE CONCAT('CREATE OR REPLACE ', CASE WHEN v.security_type = 'INVOKER' THEN 'SQL SECURITY INVOKER ' ELSE '' END, 'VIEW ', {name}, ' AS ', REPLACE(v.view_definition, CONCAT({database}, '.'), ''), CASE WHEN v.check_option IN ('LOCAL', 'CASCADED') THEN CONCAT(' WITH ', v.check_option, ' CHECK OPTION') ELSE '' END) END AS definition \
                 FROM information_schema.views v WHERE v.table_schema = DATABASE() ORDER BY v.table_name",
                name = quoted("v.table_name"),
                database = quoted("DATABASE()"),
            ),
        ),
        // The catalog has the body but not the header, so this can be
        // compared but not run.
        read(
            Shape::Objects,
            &["PROCEDURE", "FUNCTION"],
            "SELECT r.routine_name AS object_name, r.routine_type AS kind, r.routine_definition AS definition \
             FROM information_schema.routines r WHERE r.routine_schema = DATABASE() ORDER BY r.routine_type, r.routine_name",
        ),
        read(
            Shape::Objects,
            &["TRIGGER"],
            format!(
                "SELECT g.event_object_table AS table_name, g.trigger_name AS object_name, 'TRIGGER' AS kind, \
                 CONCAT('CREATE TRIGGER ', {name}, ' ', g.action_timing, ' ', g.event_manipulation, ' ON ', {table}, ' FOR EACH ROW ', g.action_statement) AS definition \
                 FROM information_schema.triggers g WHERE g.trigger_schema = DATABASE() ORDER BY g.trigger_name",
                name = quoted("g.trigger_name"),
                table = quoted("g.event_object_table"),
            ),
        ),
    ];
    // MySQL 8.0.16 and MariaDB 10.3.10 brought the catalog table.
    if since(Version::new(8, 0, 16), Version::new(10, 3, 10)) {
        let (table_of, tail, join) = if maria {
            ("k.table_name", "')'", "")
        } else {
            (
                "u.table_name",
                "CASE WHEN u.enforced = 'NO' THEN ') NOT ENFORCED' ELSE ')' END",
                " JOIN information_schema.table_constraints u ON u.constraint_schema = k.constraint_schema AND u.constraint_name = k.constraint_name AND u.constraint_type = 'CHECK'",
            )
        };
        out.push(read(
            Shape::Objects,
            &["CHECK CONSTRAINT"],
            format!(
                "SELECT {table_of} AS table_name, k.constraint_name AS object_name, 'CHECK CONSTRAINT' AS kind, \
                 CASE WHEN k.check_clause IS NOT NULL THEN CONCAT('ALTER TABLE ', {table}, ' ADD CONSTRAINT ', {name}, ' CHECK (') END AS definition, k.check_clause AS check_clause, {tail} AS tail \
                 FROM information_schema.check_constraints k{join} WHERE k.constraint_schema = DATABASE() ORDER BY 1, 2",
                table = quoted(table_of),
                name = quoted("k.constraint_name"),
            ),
        ));
    }
    out
}

fn sqlite() -> Vec<Read> {
    vec![
        read(
            Shape::Columns,
            TABLES,
            "SELECT m.name AS table_name, c.name AS column_name, c.type AS data_type, CASE WHEN c.\"notnull\" = 1 THEN 'NO' ELSE 'YES' END AS is_nullable, c.dflt_value AS default_text, CASE c.hidden WHEN 2 THEN 'GENERATED VIRTUAL' WHEN 3 THEN 'GENERATED STORED' ELSE '' END AS extra FROM sqlite_master m JOIN pragma_table_xinfo(m.name) c WHERE m.type = 'table' AND m.name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY m.name, c.cid",
        ),
        read(
            Shape::Objects,
            &["TABLE", "VIEW", "INDEX", "TRIGGER"],
            "SELECT name AS object_name, CASE WHEN type IN ('index', 'trigger') THEN tbl_name END AS table_name, UPPER(type) AS kind, sql AS definition FROM sqlite_master WHERE type IN ('table', 'view', 'index', 'trigger') AND sql IS NOT NULL AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY type, name",
        ),
    ]
}

fn duckdb() -> Vec<Read> {
    vec![
        read(
            Shape::Columns,
            TABLES,
            "SELECT t.schema_name AS schema_name, t.table_name AS table_name, c.column_name AS column_name, c.data_type AS data_type, CASE WHEN c.is_nullable THEN 'YES' ELSE 'NO' END AS is_nullable, c.column_default AS default_text, '' AS extra FROM duckdb_tables() t JOIN duckdb_columns() c ON c.table_oid = t.table_oid AND c.database_name = t.database_name AND c.schema_name = t.schema_name WHERE t.database_name = current_database() AND NOT t.internal ORDER BY t.schema_name, t.table_name, c.column_index",
        ),
        read(
            Shape::Objects,
            TABLES,
            "SELECT schema_name, table_name AS object_name, 'TABLE' AS kind, sql AS definition FROM duckdb_tables() WHERE database_name = current_database() AND NOT internal ORDER BY 1, 2",
        ),
        read(
            Shape::Objects,
            &["VIEW"],
            "SELECT schema_name, view_name AS object_name, 'VIEW' AS kind, sql AS definition FROM duckdb_views() WHERE database_name = current_database() AND NOT internal ORDER BY 1, 2",
        ),
        read(
            Shape::Objects,
            &["INDEX"],
            "SELECT schema_name, table_name, index_name AS object_name, 'INDEX' AS kind, sql AS definition FROM duckdb_indexes() WHERE database_name = current_database() ORDER BY 1, 2, 3",
        ),
    ]
}

fn clickhouse() -> Vec<Read> {
    const PLAIN: &str = "engine NOT IN ('View', 'LiveView', 'WindowView', 'MaterializedView', 'Dictionary') AND name NOT LIKE '.inner%'";
    vec![
        read(
            Shape::Columns,
            TABLES,
            format!(
                "SELECT table AS table_name, name AS column_name, type AS data_type, if(startsWith(type, 'Nullable('), 'YES', 'NO') AS is_nullable, if(default_kind = 'DEFAULT', default_expression, NULL) AS default_text, if(default_kind IN ('', 'DEFAULT'), '', concat(default_kind, ' ', default_expression)) AS extra FROM system.columns WHERE database = currentDatabase() AND table IN (SELECT name FROM system.tables WHERE database = currentDatabase() AND {PLAIN}) ORDER BY table, position"
            ),
        ),
        // The full engine clause: order, partitions, TTL and settings.
        read(
            Shape::Objects,
            TABLES,
            format!(
                "SELECT name AS object_name, 'TABLE' AS kind, concat('-- ENGINE = ', engine_full) AS definition FROM system.tables WHERE database = currentDatabase() AND {PLAIN} ORDER BY name"
            ),
        ),
        read(
            Shape::Objects,
            &["VIEW", "MATERIALIZED VIEW", "DICTIONARY"],
            "SELECT name AS object_name, multiIf(engine = 'MaterializedView', 'MATERIALIZED VIEW', engine = 'Dictionary', 'DICTIONARY', 'VIEW') AS kind, create_table_query AS definition FROM system.tables WHERE database = currentDatabase() AND engine IN ('View', 'LiveView', 'WindowView', 'MaterializedView', 'Dictionary') ORDER BY name",
        ),
        read(
            Shape::Objects,
            &["INDEX"],
            "SELECT table AS table_name, name AS object_name, 'INDEX' AS kind, concat('ALTER TABLE ', backQuote(table), ' ADD INDEX ', backQuote(name), ' ', expr, ' TYPE ', type_full, ' GRANULARITY ', toString(granularity)) AS definition FROM system.data_skipping_indices WHERE database = currentDatabase() ORDER BY 1, 2",
        ),
    ]
}

fn oracle() -> Vec<Read> {
    const CUR: &str = "SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')";
    let quoted = |name: &str| format!("'\"' || {name} || '\"'");
    let key_columns = |owner: &str, name: &str| {
        format!(
            "(SELECT LISTAGG('\"' || cc.column_name || '\"', ', ') WITHIN GROUP (ORDER BY cc.position) FROM all_cons_columns cc WHERE cc.owner = {owner} AND cc.constraint_name = {name})"
        )
    };
    vec![
        read(
            Shape::Columns,
            TABLES,
            format!(
                "SELECT t.table_name AS table_name, c.column_name AS column_name, \
                 CASE WHEN c.data_type IN ('VARCHAR2', 'CHAR') THEN c.data_type || '(' || c.char_length || CASE c.char_used WHEN 'C' THEN ' CHAR' ELSE ' BYTE' END || ')' \
                 WHEN c.data_type IN ('NVARCHAR2', 'NCHAR') THEN c.data_type || '(' || c.char_length || ')' \
                 WHEN c.data_type = 'RAW' THEN 'RAW(' || c.data_length || ')' \
                 WHEN c.data_type = 'NUMBER' AND c.data_precision IS NOT NULL THEN 'NUMBER(' || c.data_precision || ',' || NVL(c.data_scale, 0) || ')' \
                 WHEN c.data_type = 'NUMBER' AND c.data_scale = 0 THEN 'NUMBER(38,0)' ELSE c.data_type END AS data_type, \
                 CASE c.nullable WHEN 'Y' THEN 'YES' ELSE 'NO' END AS is_nullable, \
                 c.data_default AS default_text, \
                 CASE WHEN c.identity_column = 'YES' THEN 'GENERATED AS IDENTITY' WHEN c.virtual_column = 'YES' THEN 'GENERATED VIRTUAL' ELSE '' END AS extra \
                 FROM all_tables t JOIN all_tab_cols c ON c.owner = t.owner AND c.table_name = t.table_name AND c.hidden_column = 'NO' \
                 WHERE t.owner = {CUR} AND t.table_name NOT LIKE 'BIN$%' AND t.nested = 'NO' AND t.secondary = 'N' \
                 AND NOT EXISTS (SELECT 1 FROM all_mviews m WHERE m.owner = t.owner AND m.mview_name = t.table_name) ORDER BY t.table_name, c.column_id"
            ),
        ),
        // A name the server made up differs between databases, so such a
        // constraint goes by what it covers. NOT NULL is with the columns.
        read(
            Shape::Objects,
            &["PRIMARY KEY", "UNIQUE CONSTRAINT", "CHECK CONSTRAINT"],
            format!(
                "SELECT k.table_name AS table_name, CASE WHEN k.generated = 'USER NAME' THEN k.constraint_name ELSE '(' || k.body || ')' END AS object_name, \
                 CASE k.constraint_type WHEN 'P' THEN 'PRIMARY KEY' WHEN 'U' THEN 'UNIQUE CONSTRAINT' ELSE 'CHECK CONSTRAINT' END AS kind, \
                 'ALTER TABLE ' || {table} || ' ADD ' || CASE WHEN k.generated = 'USER NAME' THEN 'CONSTRAINT ' || {name} || ' ' ELSE '' END || CASE k.constraint_type WHEN 'P' THEN 'PRIMARY KEY (' WHEN 'U' THEN 'UNIQUE (' ELSE 'CHECK (' END || k.body || ')' || CASE k.status WHEN 'DISABLED' THEN ' DISABLE' ELSE '' END AS definition \
                 FROM (SELECT c.table_name, c.constraint_name, c.constraint_type, c.generated, c.status, CASE WHEN c.constraint_type = 'C' THEN c.search_condition_vc ELSE {cols} END AS body \
                 FROM all_constraints c WHERE c.owner = {CUR} AND c.constraint_type IN ('P', 'U', 'C') AND c.table_name NOT LIKE 'BIN$%') k \
                 WHERE k.constraint_type <> 'C' OR k.generated = 'USER NAME' OR k.body NOT LIKE '%IS NOT NULL' ORDER BY 1, 2",
                table = quoted("k.table_name"),
                name = quoted("k.constraint_name"),
                cols = key_columns("c.owner", "c.constraint_name"),
            ),
        ),
        read(
            Shape::Objects,
            &["FOREIGN KEY"],
            format!(
                "SELECT k.table_name AS table_name, CASE WHEN k.generated = 'USER NAME' THEN k.constraint_name ELSE '(' || k.cols || ')' END AS object_name, 'FOREIGN KEY' AS kind, \
                 'ALTER TABLE ' || {table} || ' ADD ' || CASE WHEN k.generated = 'USER NAME' THEN 'CONSTRAINT ' || {name} || ' ' ELSE '' END || 'FOREIGN KEY (' || k.cols || ') REFERENCES ' || CASE WHEN k.r_owner = k.owner THEN '' ELSE {other} || '.' END || {target} || ' (' || k.r_cols || ')' || CASE k.delete_rule WHEN 'NO ACTION' THEN '' ELSE ' ON DELETE ' || k.delete_rule END || CASE k.status WHEN 'DISABLED' THEN ' DISABLE' ELSE '' END AS definition \
                 FROM (SELECT c.owner, c.table_name, c.constraint_name, c.generated, c.status, c.delete_rule, c.r_owner, r.table_name AS r_table, {cols} AS cols, {r_cols} AS r_cols \
                 FROM all_constraints c JOIN all_constraints r ON r.owner = c.r_owner AND r.constraint_name = c.r_constraint_name \
                 WHERE c.owner = {CUR} AND c.constraint_type = 'R' AND c.table_name NOT LIKE 'BIN$%') k ORDER BY 1, 2",
                table = quoted("k.table_name"),
                name = quoted("k.constraint_name"),
                other = quoted("k.r_owner"),
                target = quoted("k.r_table"),
                cols = key_columns("c.owner", "c.constraint_name"),
                r_cols = key_columns("c.r_owner", "c.r_constraint_name"),
            ),
        ),
        // The text column that can be read whole ends at 4,000 characters; a
        // longer view counts as not readable.
        read(
            Shape::Objects,
            &["VIEW"],
            format!(
                "SELECT v.view_name AS object_name, 'VIEW' AS kind, CASE WHEN v.text_length <= 3800 THEN 'CREATE OR REPLACE VIEW ' || {name} || ' AS ' || v.text_vc END AS definition FROM all_views v WHERE v.owner = {CUR} ORDER BY v.view_name",
                name = quoted("v.view_name"),
            ),
        ),
        read(
            Shape::OracleSource,
            &[
                "PROCEDURE",
                "FUNCTION",
                "PACKAGE",
                "PACKAGE BODY",
                "TRIGGER",
                "TYPE",
                "TYPE BODY",
            ],
            format!(
                "SELECT s.name AS object_name, s.type AS kind, s.text || CASE WHEN s.type = 'TRIGGER' AND s.line = (SELECT MAX(l.line) FROM all_source l WHERE l.owner = s.owner AND l.type = s.type AND l.name = s.name) AND EXISTS (SELECT 1 FROM all_triggers t WHERE t.owner = s.owner AND t.trigger_name = s.name AND t.status = 'DISABLED') THEN ' {NOT_IN_EFFECT}' ELSE '' END AS definition FROM all_source s WHERE s.owner = {CUR} AND s.type IN ('PROCEDURE', 'FUNCTION', 'PACKAGE', 'PACKAGE BODY', 'TRIGGER', 'TYPE', 'TYPE BODY') AND s.name NOT LIKE 'BIN$%' ORDER BY s.type, s.name, s.line"
            ),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::ResultColumn;
    use sqlly_intel::query::safety::classify_select_only_for;

    fn table(columns: &[&str], rows: &[&[Option<&str>]]) -> ToolTable {
        ToolTable {
            columns: columns
                .iter()
                .map(|name| ResultColumn {
                    name: name.to_string(),
                    data_type: "text".into(),
                    nullable: true,
                })
                .collect(),
            rows: rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| {
                            cell.map_or(CellValue::Null, |c| CellValue::String(c.to_string()))
                        })
                        .collect()
                })
                .collect(),
            truncated: false,
        }
    }

    /// `read_table` refuses anything else, so a word in a query that looks
    /// like a change would leave a kind unseen for ever.
    #[test]
    fn every_catalog_read_is_a_read() {
        for db in DatabaseType::ALL.into_iter().filter(|db| is_supported(*db)) {
            for version in [None, Version::parse("9.6"), Version::parse("99")] {
                let mut all: Vec<String> = [false, true]
                    .into_iter()
                    .flat_map(|maria| reads(db, version, maria))
                    .map(|r| r.sql)
                    .collect();
                assert!(!all.is_empty(), "{db:?}");
                all.push(version_sql(db).into());
                if db.connection_kind() == ConnectionKind::MySqlWire {
                    all.push(CURRENT_DATABASE.into());
                }
                all.extend(visibility_sql(db).map(str::to_string));
                for sql in all {
                    let verdict = classify_select_only_for(db, &sql);
                    assert!(verdict.select_only, "{db:?}: {:?}\n{sql}", verdict.reason);
                }
            }
        }
    }

    /// Read without them, the script would set them back without a word.
    #[test]
    fn options_that_a_change_would_reset_are_read() {
        let sql = |db| {
            let maria = is_maria(db, None);
            let all: Vec<String> = reads(db, Version::parse("17"), maria)
                .into_iter()
                .map(|r| r.sql)
                .collect();
            all.join("\n")
        };
        for (db, parts) in [
            (
                DatabaseType::Postgres,
                vec![
                    "reloptions",
                    "attcollation",
                    "indisvalid",
                    "pg_get_partkeydef",
                ],
            ),
            (
                DatabaseType::MySql,
                vec![
                    "collation_name",
                    "v.security_type",
                    "v.check_option",
                    "u.enforced",
                ],
            ),
            (
                DatabaseType::SqlServer,
                vec![
                    "collation_name",
                    "k.is_disabled",
                    "k.is_not_trusted",
                    "ExecIsTriggerDisabled",
                ],
            ),
            (
                DatabaseType::Oracle,
                vec!["k.status", "t.status = 'DISABLED'"],
            ),
        ] {
            for part in parts {
                assert!(sql(db).contains(part), "{db:?}: {part}");
            }
        }
        let denied = visibility_sql(DatabaseType::SqlServer).unwrap();
        assert!(denied.contains("sys.database_permissions"));
    }

    fn all_sql(db: DatabaseType, version: &str) -> String {
        reads(db, Version::parse(version), is_maria(db, Some(version)))
            .into_iter()
            .map(|r| r.sql)
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn mariadb_is_known_by_its_version_text() {
        for db in [DatabaseType::MySql, DatabaseType::AmazonRds] {
            let maria = all_sql(db, "10.11.6-MariaDB-log");
            assert!(maria.contains("NULLIF(c.column_default, 'NULL')"));
            assert!(!maria.contains("u.enforced"));
            assert!(!all_sql(db, "8.0.36").contains("NULLIF(c.column_default"));
        }
    }

    #[test]
    fn a_mysql_check_is_read_as_it_was_written() {
        let rows = table(
            &[
                "table_name",
                "object_name",
                "kind",
                "definition",
                "check_clause",
                "tail",
            ],
            &[
                &[
                    Some("t"),
                    Some("c"),
                    Some("CHECK CONSTRAINT"),
                    Some("ALTER TABLE `t` ADD CONSTRAINT `c` CHECK ("),
                    Some("(`a` = _utf8mb4\\'open\\')"),
                    Some(") NOT ENFORCED"),
                ],
                &[
                    Some("t"),
                    Some("d"),
                    Some("CHECK CONSTRAINT"),
                    None,
                    None,
                    Some(")"),
                ],
            ],
        );
        let found = objects(DatabaseType::MySql, Shape::Objects, &rows);
        assert_eq!(
            found[0].text(),
            "ALTER TABLE `t` ADD CONSTRAINT `c` CHECK ((`a` = _utf8mb4'open')) NOT ENFORCED"
        );
        assert!(found[1].unreadable);
    }

    #[test]
    fn rows_that_partitions_add_are_left_out() {
        let sql = |version| all_sql(DatabaseType::Postgres, version);
        assert!(sql("16.2").contains("k.conparentid = 0"));
        assert!(!sql("10.4").contains("conparentid"));
        assert!(!all_sql(DatabaseType::CockroachDb, "13.0.0").contains("conparentid"));
        let server = all_sql(DatabaseType::SqlServer, "16.0.1000.6");
        assert!(server.contains("ic.is_included_column = 0 AND ic.key_ordinal > 0"));
        assert!(!server.contains("ic.is_included_column = 1 AND ic.key_ordinal"));
    }

    #[tokio::test]
    async fn mysql_without_a_database_is_not_an_empty_schema() {
        use crate::tool_read::test_support::{Failing, postgres};
        let profile = ConnectionProfile {
            database_type: DatabaseType::MySql,
            ..postgres()
        };
        let read = async |database: Option<&str>| {
            let answers = vec![
                table(&["v"], &[&[Some("8.0.36")]]),
                table(&["v"], &[&[database]]),
            ];
            let executor = Failing::new(answers, "no more answers");
            collect(
                executor,
                &profile,
                &Scope::default(),
                &CancellationToken::new(),
            )
            .await
        };
        assert!(matches!(read(None).await, Err(CollectError::NoDatabase)));
        assert!(matches!(
            read(Some("shop")).await,
            Err(CollectError::Read(_))
        ));
    }

    #[test]
    fn a_blank_definition_is_unreadable_and_not_empty() {
        let rows = table(
            &["schema_name", "object_name", "kind", "definition"],
            &[
                &[Some("dbo"), Some("a"), Some("VIEW"), None],
                &[
                    Some("dbo"),
                    Some("b"),
                    Some("VIEW"),
                    Some("CREATE VIEW b AS\r\nSELECT 1  "),
                ],
            ],
        );
        let found = objects(DatabaseType::SqlServer, Shape::Objects, &rows);
        assert!(found[0].unreadable);
        assert_eq!(found[1].definition, ["CREATE VIEW b AS", "SELECT 1"]);
    }

    #[test]
    fn a_table_without_columns_is_still_a_table() {
        let rows = table(
            &[
                "schema_name",
                "table_name",
                "column_name",
                "data_type",
                "is_nullable",
            ],
            &[
                &[Some("s"), Some("empty"), None, None, None],
                &[Some("s"), Some("t"), Some("a"), Some("int"), Some("NO")],
                &[Some("s"), Some("t"), Some("b"), Some("int"), Some("YES")],
            ],
        );
        let found = objects(DatabaseType::Postgres, Shape::Columns, &rows);
        assert_eq!(found.len(), 2);
        assert!(found[0].columns.is_empty());
        let nullable: Vec<bool> = found[1].columns.iter().map(|c| c.nullable).collect();
        assert_eq!(nullable, [false, true]);
    }

    #[test]
    fn a_schema_without_an_object_is_not_saved() {
        let of = |schemas: &[&str]| Baseline {
            schemas: schemas.iter().map(|s| s.to_string()).collect(),
            objects: vec![BaselineObject {
                kind: "TABLE".into(),
                schema: "public".into(),
                name: "t".into(),
                ..BaselineObject::default()
            }],
            ..Baseline::empty(DatabaseType::Postgres)
        };
        assert!(refuse_empty_schemas(&of(&[])).is_ok());
        assert!(refuse_empty_schemas(&of(&["Public"])).is_ok());
        let refused = refuse_empty_schemas(&of(&["public", "slaes"])).unwrap_err();
        assert!(refused.to_string().contains("schema slaes,"), "{refused}");
    }

    #[test]
    fn mysql_tables_bring_their_default_collation() {
        let rows = table(
            &["table_name", "table_collation", "column_name", "data_type"],
            &[&[Some("t"), Some("utf8mb4_bin"), Some("a"), Some("int")]],
        );
        let found = objects(DatabaseType::MySql, Shape::Columns, &rows);
        assert_eq!(found[0].default_collation, "utf8mb4_bin");
        let sql = all_sql(DatabaseType::MySql, "8.4.0");
        assert!(sql.contains("t.table_collation AS table_collation"));
    }

    #[test]
    fn mysql_parts_are_joined_whatever_the_names_are() {
        let columns = [
            "table_name",
            "object_name",
            "kind",
            "definition",
            "column_name",
            "middle",
            "ref_column",
            "tail",
        ];
        let row = |column, target| {
            [
                Some("t"),
                Some("f"),
                Some("FOREIGN KEY"),
                Some("ALTER TABLE `t` ADD CONSTRAINT `f` FOREIGN KEY ("),
                Some(column),
                Some(") REFERENCES `u` ("),
                Some(target),
                Some(") ON DELETE CASCADE"),
            ]
        };
        let rows = table(&columns, &[&row("a", "x"), &row("b`", "y")]);
        let found = objects(DatabaseType::MySql, Shape::MySqlKeys, &rows);
        assert_eq!(found.len(), 1);
        assert_eq!(
            found[0].text(),
            "ALTER TABLE `t` ADD CONSTRAINT `f` FOREIGN KEY (`a`, `b```) REFERENCES `u` (`x`, `y`) ON DELETE CASCADE"
        );
    }

    #[test]
    fn oracle_expressions_move_to_their_clause() {
        let mut column = BaselineColumn {
            extra: "GENERATED VIRTUAL".into(),
            default: Some("A + 1".into()),
            ..BaselineColumn::default()
        };
        oracle_clauses(&mut column);
        assert_eq!(column.extra, "GENERATED ALWAYS AS (A + 1) VIRTUAL");
        assert_eq!(column.default, None);
    }

    #[test]
    fn oracle_source_lines_become_one_statement() {
        let rows = table(
            &["object_name", "kind", "definition"],
            &[
                &[Some("P"), Some("PROCEDURE"), Some("PROCEDURE p AS\n")],
                &[Some("P"), Some("PROCEDURE"), Some("BEGIN NULL; END;\n")],
                &[Some("Q"), Some("PROCEDURE"), Some("PROCEDURE q AS\n")],
            ],
        );
        let found = objects(DatabaseType::Oracle, Shape::OracleSource, &rows);
        assert_eq!(found.len(), 2);
        assert_eq!(
            found[0].text(),
            "CREATE OR REPLACE PROCEDURE p AS\nBEGIN NULL; END;"
        );
    }

    #[test]
    fn a_stored_statement_and_its_columns_are_one_table() {
        let mut all = vec![
            BaselineObject {
                kind: "TABLE".into(),
                name: "t".into(),
                columns: vec![BaselineColumn::default()],
                ..BaselineObject::default()
            },
            BaselineObject {
                kind: "TABLE".into(),
                name: "t".into(),
                definition: vec!["CREATE TABLE t (a)".into()],
                ..BaselineObject::default()
            },
        ];
        merge_tables(&mut all);
        assert_eq!(all.len(), 1);
        assert_eq!((all[0].columns.len(), all[0].definition.len()), (1, 1));
    }

    #[tokio::test]
    async fn what_a_server_said_is_not_written_to_the_file() {
        use crate::tool_read::test_support::{Failing, postgres};
        let answers = vec![
            table(&["v"], &[&[Some("16.2")]]),
            table(
                &["schema_name", "table_name", "column_name"],
                &[&[Some("public"), Some("t"), Some("a")]],
            ),
        ];
        let executor = Failing::new(answers, "ann lost the connection to db7.internal");
        let saved = collect(
            executor,
            &postgres(),
            &Scope::default(),
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert!(!saved.unseen.is_empty());
        let file = saved.to_text();
        assert!(!file.contains("db7.internal"), "{file}");
    }

    #[test]
    fn schemas_can_be_chosen_where_objects_are_read_with_them() {
        for db in [
            DatabaseType::Postgres,
            DatabaseType::CockroachDb,
            DatabaseType::SqlServer,
            DatabaseType::DuckDb,
            DatabaseType::MySql,
            DatabaseType::MariaDb,
            DatabaseType::Sqlite,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
        ] {
            let read = all_sql(db, "16.0").contains("schema_name");
            assert_eq!(has_schemas(db), read, "{db:?}");
        }
    }

    #[tokio::test]
    async fn mysql_is_saved_without_a_schema_filter_and_says_why_not_with_one() {
        use crate::tool_read::test_support::{Failing, postgres};
        let profile = ConnectionProfile {
            database_type: DatabaseType::MySql,
            ..postgres()
        };
        let read = async |schemas: &[&str]| {
            let answers = vec![
                table(&["v"], &[&[Some("8.4.0")]]),
                table(&["v"], &[&[Some("shop")]]),
                table(&["complete"], &[&[Some("1")]]),
                table(
                    &["table_name", "column_name", "data_type"],
                    &[&[Some("t"), Some("a"), Some("int")]],
                ),
            ];
            let scope = Scope {
                schemas: schemas.iter().map(|s| s.to_string()).collect(),
                ..Scope::default()
            };
            let executor = Failing::new(answers, "no more answers");
            collect(executor, &profile, &scope, &CancellationToken::new())
                .await
                .unwrap()
        };
        let all = read(&[]).await;
        assert_eq!(all.objects.len(), 1);
        assert!(refuse_empty_schemas(&all).is_ok());
        let error = refuse_empty_schemas(&read(&["shop"]).await).unwrap_err();
        assert!(matches!(error, CollectError::NoSchemas { .. }), "{error}");
        let text = error.to_string();
        assert!(
            text.contains("MySQL") && text.contains("Leave out"),
            "{text}"
        );
    }
}
