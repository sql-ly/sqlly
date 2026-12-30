//! Catalog reads only the built-in dump needs: which schemas and objects
//! belong to the engine (never dumped), and PostgreSQL's user-defined types
//! (written before the tables that use them). Pure SQL text and row
//! parsing; `dump.rs` runs the queries.
//!
//! The explorer's own listings deliberately include the engine's schemas
//! (they fill the System Schemas folder) and, asked for one of those schemas
//! by name, list everything in it. The dump enumerates schema by schema, so
//! it has to leave them out itself.

use std::collections::{BTreeMap, BTreeSet};

use sqlly_core::CellValue;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};

use crate::dump_render::table_key;

/// Whether `schema` belongs to the engine rather than the user: its catalog,
/// `information_schema`, and the like. Never written by a whole-database
/// dump.
///
/// - PostgreSQL: `information_schema` and every `pg_` schema (`pg_catalog`,
///   `pg_toast*`, `pg_temp*`; PostgreSQL reserves the prefix, so a user
///   schema cannot have it), plus CockroachDB's `crdb_internal`.
/// - SQL Server: `sys` and `INFORMATION_SCHEMA`.
/// - MySQL/MariaDB: `mysql`, `sys`, `performance_schema`,
///   `information_schema`.
/// - ClickHouse: `system` and `information_schema`.
/// - DuckDB: `information_schema` and `pg_catalog`.
/// - SQLite/libSQL: `temp` (connection-local tables).
///
/// Oracle's schema listing already keeps to user schemas.
pub fn is_engine_schema(db: DatabaseType, schema: &str) -> bool {
    let lower = schema.to_ascii_lowercase();
    match db.connection_kind() {
        ConnectionKind::PostgresWire => {
            schema == "information_schema" || schema.starts_with("pg_") || schema == "crdb_internal"
        }
        ConnectionKind::Tds => matches!(lower.as_str(), "sys" | "information_schema"),
        ConnectionKind::MySqlWire => matches!(
            lower.as_str(),
            "mysql" | "sys" | "performance_schema" | "information_schema"
        ),
        ConnectionKind::ClickHouseHttp => matches!(lower.as_str(), "system" | "information_schema"),
        ConnectionKind::DuckDbFile => matches!(lower.as_str(), "information_schema" | "pg_catalog"),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => lower == "temp",
        _ => false,
    }
}

pub(crate) fn is_sqlite(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp
    )
}

/// The names of a SQLite connection's files: `main`, `temp` once it is used,
/// and the attached ones.
pub const ATTACHED_SQLITE_SQL: &str = "SELECT name FROM main.pragma_database_list ORDER BY seq";

/// The attached SQLite database that a dump of `database` or its `requested`
/// schemas asks for. The catalog reads only `main`, so the file would hold
/// main's data under the other name. A name that is not `listed`, such as the
/// path of the file, means `main`.
pub fn attached_sqlite<'a>(
    database: &'a str,
    listed: &[String],
    requested: Option<&'a [String]>,
) -> Option<&'a str> {
    std::iter::once(database)
        .chain(requested.unwrap_or_default().iter().map(String::as_str))
        .find(|name| {
            !name.eq_ignore_ascii_case("main")
                && listed.iter().any(|l| l.eq_ignore_ascii_case(name))
        })
}

/// Engines whose "schema" is the database itself (MySQL, ClickHouse): the
/// schema list is just the database being dumped.
fn schema_is_database(db: DatabaseType) -> bool {
    matches!(
        db.connection_kind(),
        ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp
    )
}

/// The schemas a dump of `database` writes, from the catalog's `listed`
/// schemas: the engine's own schemas are left out unless the caller named
/// them in `requested` (a schema-scoped export of `pg_catalog` gets exactly
/// that), or the database being dumped *is* that schema (an explicit dump of
/// MySQL's `mysql` database). Order is kept; duplicates are dropped.
pub fn dump_schemas(
    db: DatabaseType,
    database: &str,
    listed: Vec<String>,
    requested: Option<&[String]>,
) -> Vec<String> {
    let mut seen = BTreeSet::new();
    // The catalog gives main's objects for an attached database too: with
    // both in the list, every table would be written twice.
    let only_main = is_sqlite(db) && listed.iter().any(|s| s.eq_ignore_ascii_case("main"));
    listed
        .into_iter()
        .filter(|schema| !only_main || schema.eq_ignore_ascii_case("main"))
        .filter(|schema| match requested {
            Some(list) => list.iter().any(|s| s == schema),
            None => {
                !is_engine_schema(db, schema)
                    || (schema_is_database(db) && schema.eq_ignore_ascii_case(database))
            }
        })
        .filter(|schema| seen.insert(schema.clone()))
        .collect()
}

/// Objects inside user schemas that the engine or an extension owns, as
/// `(schema, name)` rows: PostgreSQL relations and routines an extension
/// created (`pg_depend.deptype = 'e'`; a routine name is listed only when
/// every overload of it belongs to an extension), and SQL Server's
/// `is_ms_shipped` objects. `None` where the engine has no such objects.
/// The extension's own `CREATE EXTENSION` recreates them on restore.
pub fn engine_owned_objects_sql(db: DatabaseType) -> Option<&'static str> {
    match db.connection_kind() {
        // CockroachDB has no extensions.
        ConnectionKind::PostgresWire if db != DatabaseType::CockroachDb => Some(
            "SELECT n.nspname AS schema_name, c.relname AS name FROM pg_catalog.pg_class c \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e') \
             UNION ALL \
             SELECT n.nspname, p.proname FROM pg_catalog.pg_proc p \
             JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace \
             WHERE n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_' \
             GROUP BY n.nspname, p.proname \
             HAVING bool_and(EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e'))",
        ),
        ConnectionKind::Tds => Some(
            "SELECT SCHEMA_NAME(o.schema_id) AS schema_name, o.name FROM sys.objects o \
             WHERE o.is_ms_shipped = 1 AND o.type IN (N'U', N'V', N'P', N'FN', N'IF', N'TF', N'TR')",
        ),
        _ => None,
    }
}

/// The dump labels (`schema.name`) of [`engine_owned_objects_sql`]'s rows.
pub fn engine_owned_labels(rows: &[Vec<CellValue>]) -> BTreeSet<String> {
    rows.iter()
        .filter_map(|row| {
            let schema = cell_text(row.first())?;
            let name = cell_text(row.get(1))?;
            Some(table_key(&schema, &name))
        })
        .collect()
}

/// PostgreSQL's user-defined types a table column can use: enums, domains,
/// and standalone composite types. One row per enum label, per composite
/// attribute, and per domain: `(schema, name, kind, part, position)`, where
/// `kind` is `e` / `d` / `c`, `part` is the label, the attribute's
/// `name type`, or the domain's `base type [DEFAULT …] [NOT NULL]
/// [CONSTRAINT …]` text, and `position` orders the parts (enum labels by
/// `pg_enum.enumsortorder`, attributes by number). Types in the engine's
/// schemas and types an extension owns are left out.
pub const PG_USER_TYPES_SQL: &str = "SELECT n.nspname AS schema_name, t.typname AS name, 'e' AS kind, e.enumlabel AS part, e.enumsortorder::float8 AS position \
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace JOIN pg_catalog.pg_enum e ON e.enumtypid = t.oid \
    WHERE t.typtype = 'e' AND n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_' \
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e') \
    UNION ALL \
    SELECT n.nspname, t.typname, 'd', pg_catalog.format_type(t.typbasetype, t.typtypmod) \
    || COALESCE(' DEFAULT ' || t.typdefault, '') \
    || CASE WHEN t.typnotnull THEN ' NOT NULL' ELSE '' END \
    || COALESCE((SELECT string_agg(' CONSTRAINT ' || pg_catalog.quote_ident(con.conname) || ' ' || pg_catalog.pg_get_constraintdef(con.oid), '' ORDER BY con.conname) FROM pg_catalog.pg_constraint con WHERE con.contypid = t.oid AND con.contype = 'c'), ''), 0::float8 \
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
    WHERE t.typtype = 'd' AND n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_' \
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e') \
    UNION ALL \
    SELECT n.nspname, t.typname, 'c', pg_catalog.quote_ident(a.attname) || ' ' || pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnum::float8 \
    FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace \
    JOIN pg_catalog.pg_class c ON c.oid = t.typrelid AND c.relkind = 'c' \
    JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped \
    WHERE t.typtype = 'c' AND n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_' \
    AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')";

/// What a [`PgUserType`] is. The order is the creation order: a domain can
/// be over an enum, and a composite can hold either.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PgTypeKind {
    Enum,
    Domain,
    Composite,
}

/// One PostgreSQL user-defined type, its parts in order.
#[derive(Debug, Clone, PartialEq)]
pub struct PgUserType {
    pub schema: String,
    pub name: String,
    pub kind: PgTypeKind,
    /// Enum labels (raw), composite attributes (`name type`, already
    /// quoted by the catalog), or the single domain definition.
    pub parts: Vec<String>,
}

impl PgUserType {
    fn qualified(&self, db: DatabaseType) -> String {
        format!(
            "{}.{}",
            db.quote_identifier(&self.schema),
            db.quote_identifier(&self.name)
        )
    }

    /// `CREATE TYPE … AS ENUM (…)`, `CREATE DOMAIN … AS …`, or
    /// `CREATE TYPE … AS (…)`.
    pub fn create_sql(&self, db: DatabaseType) -> String {
        let q = self.qualified(db);
        match self.kind {
            PgTypeKind::Enum => {
                let labels = self
                    .parts
                    .iter()
                    .map(|label| db.string_literal(label))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("CREATE TYPE {q} AS ENUM ({labels});")
            }
            PgTypeKind::Domain => format!(
                "CREATE DOMAIN {q} AS {};",
                self.parts.first().map(String::as_str).unwrap_or("text")
            ),
            PgTypeKind::Composite => format!("CREATE TYPE {q} AS ({});", self.parts.join(", ")),
        }
    }

    /// `DROP TYPE IF EXISTS …` / `DROP DOMAIN IF EXISTS …` (no CASCADE: the
    /// tables that use it are dropped first).
    pub fn drop_sql(&self, db: DatabaseType) -> String {
        let what = match self.kind {
            PgTypeKind::Domain => "DOMAIN",
            PgTypeKind::Enum | PgTypeKind::Composite => "TYPE",
        };
        format!("DROP {what} IF EXISTS {};", self.qualified(db))
    }
}

/// Group [`PG_USER_TYPES_SQL`]'s rows into types, each type's parts in
/// `position` order, the types in creation order (enums, then domains, then
/// composites; by schema and name within a kind). Rows of unknown kind are
/// ignored.
pub fn parse_pg_user_types(rows: &[Vec<CellValue>]) -> Vec<PgUserType> {
    let mut grouped: BTreeMap<(PgTypeKind, String, String), Vec<(f64, String)>> = BTreeMap::new();
    for row in rows {
        let (Some(schema), Some(name), Some(kind), Some(part)) = (
            cell_text(row.first()),
            cell_text(row.get(1)),
            cell_text(row.get(2)),
            cell_text(row.get(3)),
        ) else {
            continue;
        };
        let kind = match kind.as_str() {
            "e" => PgTypeKind::Enum,
            "d" => PgTypeKind::Domain,
            "c" => PgTypeKind::Composite,
            _ => continue,
        };
        let position = cell_number(row.get(4)).unwrap_or(0.0);
        grouped
            .entry((kind, schema, name))
            .or_default()
            .push((position, part));
    }
    grouped
        .into_iter()
        .map(|((kind, schema, name), mut parts)| {
            parts.sort_by(|a, b| a.0.total_cmp(&b.0));
            PgUserType {
                schema,
                name,
                kind,
                parts: parts.into_iter().map(|(_, part)| part).collect(),
            }
        })
        .collect()
}

/// The extensions installed in a PostgreSQL database, as `(name, schema)`
/// rows. `plpgsql` is left out: every database has it.
pub const PG_EXTENSIONS_SQL: &str = "SELECT e.extname, n.nspname FROM pg_catalog.pg_extension e \
    JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace \
    WHERE e.extname <> 'plpgsql' ORDER BY e.extname";

/// One installed PostgreSQL extension.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgExtension {
    pub name: String,
    pub schema: String,
}

impl PgExtension {
    /// `CREATE EXTENSION IF NOT EXISTS "name" WITH SCHEMA "schema";`. A
    /// dump never drops an extension: other databases' objects, or objects
    /// outside the dump, may rely on it.
    pub fn create_sql(&self, db: DatabaseType) -> String {
        if self.schema.is_empty() {
            return format!(
                "CREATE EXTENSION IF NOT EXISTS {};",
                db.quote_identifier(&self.name)
            );
        }
        format!(
            "CREATE EXTENSION IF NOT EXISTS {} WITH SCHEMA {};",
            db.quote_identifier(&self.name),
            db.quote_identifier(&self.schema)
        )
    }
}

/// [`PG_EXTENSIONS_SQL`]'s rows; incomplete rows and `plpgsql` are ignored.
pub fn parse_pg_extensions(rows: &[Vec<CellValue>]) -> Vec<PgExtension> {
    rows.iter()
        .filter_map(|row| {
            let name = cell_text(row.first())?;
            let schema = cell_text(row.get(1)).unwrap_or_default();
            (!name.is_empty() && name != "plpgsql").then_some(PgExtension { name, schema })
        })
        .collect()
}

/// Whether the sequence `seq` (`pg_sequence`, its `pg_class` row
/// `seq_class`) is exactly what `serial` / `bigserial` / `smallserial`
/// creates for column `att` of table `table_class`: named
/// `<table>_<column>_seq` in the table's schema, of the column's type, with
/// every setting at its default, on a NOT NULL column. Shared by the table
/// snapshot (which then writes the column as `serial`) and the dump's
/// sequence list (which then leaves the sequence to the table), so the two
/// always agree.
pub(crate) fn pg_standard_serial_predicate(
    seq: &str,
    seq_class: &str,
    table_class: &str,
    att: &str,
) -> String {
    format!(
        "({seq_class}.relname = {table_class}.relname || '_' || {att}.attname || '_seq' \
         AND {seq_class}.relnamespace = {table_class}.relnamespace \
         AND {att}.attnotnull AND {seq}.seqtypid = {att}.atttypid \
         AND {seq}.seqtypid IN ('pg_catalog.int2'::regtype, 'pg_catalog.int4'::regtype, 'pg_catalog.int8'::regtype) \
         AND {seq}.seqstart = 1 AND {seq}.seqincrement = 1 AND {seq}.seqmin = 1 AND {seq}.seqcache = 1 \
         AND NOT {seq}.seqcycle \
         AND {seq}.seqmax = CASE {seq}.seqtypid WHEN 'pg_catalog.int2'::regtype THEN 32767 \
         WHEN 'pg_catalog.int4'::regtype THEN 2147483647 ELSE 9223372036854775807 END)"
    )
}

/// Every sequence in a user schema except those an extension owns, with
/// its settings, its current value, and the column that owns it, if any:
/// `(schema, name, type, start, increment, min, max, cache, cycle,
/// last_value, readable, owner schema, owner table, owner column, owner
/// kind, as_serial)`. `owner kind` is `a` (a serial or `OWNED BY`) or `i`
/// (an identity column); `last_value` is NULL until the sequence is first
/// used or when it cannot be read (`readable` = 0); `as_serial` is 1 when
/// the owning column is written as `serial` (see
/// [`pg_standard_serial_predicate`]), whose CREATE TABLE makes the sequence
/// itself.
pub fn pg_sequences_sql() -> String {
    format!(
        "SELECT sn.nspname, sc.relname, pg_catalog.format_type(s.seqtypid, NULL), \
         s.seqstart::text, s.seqincrement::text, s.seqmin::text, s.seqmax::text, s.seqcache::text, s.seqcycle::int, \
         CASE WHEN pg_catalog.has_sequence_privilege(s.seqrelid, 'SELECT') THEN \
         (SELECT ps.last_value::text FROM pg_catalog.pg_sequences ps WHERE ps.schemaname = sn.nspname AND ps.sequencename = sc.relname) END AS last_value, \
         pg_catalog.has_sequence_privilege(s.seqrelid, 'SELECT')::int AS readable, \
         tn.nspname, t.relname, a.attname, d.deptype::text, \
         COALESCE(d.deptype = 'a' AND a.attidentity = '' \
         AND pg_catalog.pg_get_expr(ad.adbin, ad.adrelid) = 'nextval(''' || s.seqrelid::regclass::text || '''::regclass)' \
         AND {}, false)::int AS as_serial \
         FROM pg_catalog.pg_sequence s \
         JOIN pg_catalog.pg_class sc ON sc.oid = s.seqrelid \
         JOIN pg_catalog.pg_namespace sn ON sn.oid = sc.relnamespace \
         LEFT JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = s.seqrelid \
         AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjsubid > 0 AND d.deptype IN ('a', 'i') \
         LEFT JOIN pg_catalog.pg_class t ON t.oid = d.refobjid \
         LEFT JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace \
         LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid \
         LEFT JOIN pg_catalog.pg_attrdef ad ON ad.adrelid = a.attrelid AND ad.adnum = a.attnum \
         WHERE sn.nspname <> 'information_schema' AND left(sn.nspname, 3) <> 'pg_' \
         AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend x WHERE x.classid = 'pg_catalog.pg_class'::regclass \
         AND x.objid = s.seqrelid AND 'e' = x.deptype) \
         ORDER BY 1, 2",
        pg_standard_serial_predicate("s", "sc", "t", "a")
    )
}

/// The column a sequence belongs to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgSequenceOwner {
    pub schema: String,
    pub table: String,
    pub column: String,
    /// An identity column's own sequence (vs a serial / `OWNED BY`).
    pub identity: bool,
}

/// One PostgreSQL sequence from [`pg_sequences_sql`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PgSequence {
    pub schema: String,
    pub name: String,
    pub type_name: String,
    pub start: String,
    pub increment: String,
    pub min: String,
    pub max: String,
    pub cache: String,
    pub cycle: bool,
    /// The value the sequence last handed out; `None` before first use or
    /// when it cannot be read.
    pub last_value: Option<String>,
    pub readable: bool,
    pub owner: Option<PgSequenceOwner>,
    /// The owning column is written as `serial`, which creates this
    /// sequence along with the table.
    pub as_serial: bool,
}

impl PgSequence {
    pub fn label(&self) -> String {
        table_key(&self.schema, &self.name)
    }

    fn qualified(&self, db: DatabaseType) -> String {
        format!(
            "{}.{}",
            db.quote_identifier(&self.schema),
            db.quote_identifier(&self.name)
        )
    }

    /// Whether the dump creates this sequence itself (`CREATE SEQUENCE`):
    /// every sequence except an identity column's and a `serial`'s, which
    /// their CREATE TABLE makes.
    pub fn is_explicit(&self) -> bool {
        match &self.owner {
            None => true,
            Some(owner) => !owner.identity && !self.as_serial,
        }
    }

    /// `CREATE SEQUENCE IF NOT EXISTS … AS type INCREMENT BY … MINVALUE …
    /// MAXVALUE … START WITH … CACHE … [NO] CYCLE;`
    pub fn create_sql(&self, db: DatabaseType) -> String {
        let as_type = if self.type_name.is_empty() {
            String::new()
        } else {
            format!(" AS {}", self.type_name)
        };
        format!(
            "CREATE SEQUENCE IF NOT EXISTS {}{as_type} INCREMENT BY {} MINVALUE {} MAXVALUE {} START WITH {} CACHE {}{};",
            self.qualified(db),
            self.increment,
            self.min,
            self.max,
            self.start,
            self.cache,
            if self.cycle { " CYCLE" } else { " NO CYCLE" }
        )
    }

    pub fn drop_sql(&self, db: DatabaseType) -> String {
        format!("DROP SEQUENCE IF EXISTS {};", self.qualified(db))
    }

    /// `ALTER SEQUENCE … OWNED BY table.column;` for an explicit sequence a
    /// column owns, written once the table exists.
    pub fn owned_by_sql(&self, db: DatabaseType) -> Option<String> {
        let owner = self.owner.as_ref().filter(|o| !o.identity)?;
        Some(format!(
            "ALTER SEQUENCE {} OWNED BY {}.{}.{};",
            self.qualified(db),
            db.quote_identifier(&owner.schema),
            db.quote_identifier(&owner.table),
            db.quote_identifier(&owner.column)
        ))
    }

    /// Puts the restored sequence where the source's was, so later inserts
    /// don't collide with restored rows: `setval(…, last_value, true)`.
    /// A column's sequence is found through `pg_get_serial_sequence`, which
    /// works whatever the restored sequence is called. `None` before first
    /// use (a fresh sequence is already right) or when the value could not
    /// be read.
    pub fn setval_sql(&self, db: DatabaseType) -> Option<String> {
        let value = self
            .last_value
            .as_deref()
            .filter(|v| v.parse::<i128>().is_ok())?;
        let target = match &self.owner {
            Some(owner) => format!(
                "pg_catalog.pg_get_serial_sequence({}, {})",
                db.string_literal(&format!(
                    "{}.{}",
                    db.quote_identifier(&owner.schema),
                    db.quote_identifier(&owner.table)
                )),
                db.string_literal(&owner.column)
            ),
            None => db.string_literal(&self.qualified(db)),
        };
        Some(format!(
            "SELECT pg_catalog.setval({target}, {value}, true);"
        ))
    }
}

/// [`pg_sequences_sql`]'s rows; rows without a schema and name are ignored.
pub fn parse_pg_sequences(rows: &[Vec<CellValue>]) -> Vec<PgSequence> {
    rows.iter()
        .filter_map(|row| {
            let text = |i: usize| cell_text(row.get(i)).unwrap_or_default();
            let flag = |i: usize| match row.get(i) {
                Some(CellValue::Bool(b)) => *b,
                Some(CellValue::I64(n)) => *n != 0,
                Some(CellValue::String(s)) => matches!(s.as_str(), "1" | "t" | "true"),
                _ => false,
            };
            let schema = cell_text(row.first())?;
            let name = cell_text(row.get(1))?;
            if schema.is_empty() || name.is_empty() {
                return None;
            }
            let owner = match (
                cell_text(row.get(11)),
                cell_text(row.get(12)),
                cell_text(row.get(13)),
            ) {
                (Some(schema), Some(table), Some(column)) if !table.is_empty() => {
                    Some(PgSequenceOwner {
                        schema,
                        table,
                        column,
                        identity: text(14) == "i",
                    })
                }
                _ => None,
            };
            Some(PgSequence {
                schema,
                name,
                type_name: text(2),
                start: text(3),
                increment: text(4),
                min: text(5),
                max: text(6),
                cache: text(7),
                cycle: flag(8),
                last_value: cell_text(row.get(9)).filter(|v| !v.is_empty()),
                readable: flag(10),
                owner,
                as_serial: flag(15),
            })
        })
        .collect()
}

/// What a PostgreSQL dump needs to order views and routines: one row per
/// dependency, `(schema, name, kind, ref schema, ref name)`, where `kind`
/// is the dependent's: `v` (view) or `m` (materialized view) reading a
/// relation or calling a function, or `f` for a function whose signature
/// or body names a relation (its row type, or a SQL-standard body's
/// tables). Every view and materialized view also gets one row with no
/// reference, so materialized views are known even when they read nothing.
pub const PG_DEPENDENCIES_SQL: &str = "SELECT vn.nspname, v.relname, v.relkind::text, rn.nspname, r.relname \
    FROM pg_catalog.pg_rewrite rw JOIN pg_catalog.pg_class v ON v.oid = rw.ev_class \
    JOIN pg_catalog.pg_namespace vn ON vn.oid = v.relnamespace \
    JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.objid = rw.oid \
    AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid <> v.oid \
    JOIN pg_catalog.pg_class r ON r.oid = d.refobjid JOIN pg_catalog.pg_namespace rn ON rn.oid = r.relnamespace \
    WHERE v.relkind IN ('v', 'm') \
    UNION \
    SELECT vn.nspname, v.relname, v.relkind::text, pn.nspname, p.proname \
    FROM pg_catalog.pg_rewrite rw JOIN pg_catalog.pg_class v ON v.oid = rw.ev_class \
    JOIN pg_catalog.pg_namespace vn ON vn.oid = v.relnamespace \
    JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.objid = rw.oid \
    AND d.refclassid = 'pg_catalog.pg_proc'::regclass \
    JOIN pg_catalog.pg_proc p ON p.oid = d.refobjid JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace \
    WHERE v.relkind IN ('v', 'm') \
    UNION \
    SELECT pn.nspname, p.proname, 'f', rn.nspname, r.relname \
    FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace pn ON pn.oid = p.pronamespace \
    JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid \
    LEFT JOIN pg_catalog.pg_type ty ON d.refclassid = 'pg_catalog.pg_type'::regclass AND ty.oid = d.refobjid \
    JOIN pg_catalog.pg_class r ON r.oid = CASE WHEN d.refclassid = 'pg_catalog.pg_class'::regclass THEN d.refobjid ELSE ty.typrelid END \
    JOIN pg_catalog.pg_namespace rn ON rn.oid = r.relnamespace \
    WHERE r.relkind IN ('r', 'p', 'v', 'm', 'f') \
    UNION \
    SELECT n.nspname, c.relname, c.relkind::text, NULL, NULL \
    FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
    WHERE c.relkind IN ('v', 'm')";

/// [`PG_DEPENDENCIES_SQL`] as the dump uses it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PgDependencies {
    /// Labels of the materialized views.
    pub matviews: BTreeSet<String>,
    /// `(dependent label, referenced label)`: a view on a relation or a
    /// function, a function on a relation.
    pub edges: BTreeSet<(String, String)>,
    /// Functions and procedures whose signature or body names a relation,
    /// so they are created after the tables (and the views they name), not
    /// before.
    pub relation_routines: BTreeSet<String>,
}

pub fn parse_pg_dependencies(rows: &[Vec<CellValue>]) -> PgDependencies {
    let mut deps = PgDependencies::default();
    for row in rows {
        let (Some(schema), Some(name), Some(kind)) = (
            cell_text(row.first()),
            cell_text(row.get(1)),
            cell_text(row.get(2)),
        ) else {
            continue;
        };
        let label = table_key(&schema, &name);
        match kind.as_str() {
            "m" => {
                deps.matviews.insert(label.clone());
            }
            "v" => {}
            "f" => {
                deps.relation_routines.insert(label.clone());
            }
            _ => continue,
        }
        if let (Some(ref_schema), Some(ref_name)) = (cell_text(row.get(3)), cell_text(row.get(4))) {
            let target = table_key(&ref_schema, &ref_name);
            if target != label {
                deps.edges.insert((label, target));
            }
        }
    }
    deps
}

/// Order `items` (labels, in their default order) so each comes after the
/// ones it depends on in `edges` (`(dependent, dependency)`); among the
/// ready ones the default order wins. Dependencies outside `items` are
/// ignored, and a cycle keeps its members in the default order. Returns
/// indexes into `items`.
pub fn dependency_order(items: &[String], edges: &BTreeSet<(String, String)>) -> Vec<usize> {
    let mut remaining: Vec<usize> = (0..items.len()).collect();
    let mut placed: BTreeSet<&str> = BTreeSet::new();
    let mut out = Vec::with_capacity(items.len());
    let in_set: BTreeSet<&str> = items.iter().map(String::as_str).collect();
    while !remaining.is_empty() {
        let ready = remaining.iter().position(|&i| {
            edges.iter().all(|(dependent, dependency)| {
                dependent != &items[i]
                    || dependency == &items[i]
                    || !in_set.contains(dependency.as_str())
                    || placed.contains(dependency.as_str())
            })
        });
        // A cycle: take the next one in the default order.
        let pick = ready.unwrap_or(0);
        let index = remaining.remove(pick);
        placed.insert(items[index].as_str());
        out.push(index);
    }
    out
}

/// What a PostgreSQL structure dump writes before its first object.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PgPrelude {
    pub sql: String,
}

/// The pieces of [`pg_structure_prelude`].
#[derive(Debug, Clone, Copy, Default)]
pub struct PgPreludeParts<'a> {
    pub schemas: &'a [String],
    pub extensions: &'a [PgExtension],
    pub types: &'a [PgUserType],
    /// Sequences the dump creates itself (see [`PgSequence::is_explicit`]).
    pub sequences: &'a [PgSequence],
    /// The objects' own DROP statements, already in drop order (dependents
    /// first); written before every other DROP.
    pub object_drops: &'a [String],
    /// Drop before creating (Drop objects if they exist).
    pub drop: bool,
    /// The dump creates functions or procedures: their bodies are not
    /// checked at creation, so one may name a table created after it (what
    /// pg_dump does too).
    pub routines: bool,
}

/// The start of a PostgreSQL structure dump. With `drop`, every DROP comes
/// first, dependents before what they depend on: the objects (views before
/// the tables they read; see `object_drops`), then the dump's own
/// sequences, then the user types (newest first). Extensions are never
/// dropped. Then `CREATE SCHEMA IF NOT EXISTS` for every schema but
/// `public` (which every database has), `CREATE EXTENSION IF NOT EXISTS`
/// for every installed extension, each user-defined type in creation
/// order, and the sequences, so the tables after it can use them all.
pub fn pg_structure_prelude(db: DatabaseType, parts: PgPreludeParts<'_>) -> PgPrelude {
    let mut out = String::new();
    if parts.routines {
        out.push_str("SET check_function_bodies = false;\n");
    }
    if parts.drop {
        for stmt in parts.object_drops {
            out.push_str(stmt);
            out.push('\n');
        }
        for sequence in parts.sequences.iter().rev() {
            out.push_str(&sequence.drop_sql(db));
            out.push('\n');
        }
        for user_type in parts.types.iter().rev() {
            out.push_str(&user_type.drop_sql(db));
            out.push('\n');
        }
    }
    let mut created_schemas: Vec<&str> = Vec::new();
    let extension_schemas = parts.extensions.iter().map(|e| e.schema.as_str());
    for schema in parts
        .schemas
        .iter()
        .map(String::as_str)
        .chain(extension_schemas)
    {
        if schema.is_empty() || schema == "public" || created_schemas.contains(&schema) {
            continue;
        }
        created_schemas.push(schema);
        out.push_str(&format!(
            "CREATE SCHEMA IF NOT EXISTS {};\n",
            db.quote_identifier(schema)
        ));
    }
    for extension in parts.extensions {
        out.push_str(&extension.create_sql(db));
        out.push('\n');
    }
    for user_type in parts.types {
        out.push_str(&user_type.create_sql(db));
        out.push('\n');
    }
    for sequence in parts.sequences {
        out.push_str(&sequence.create_sql(db));
        out.push('\n');
    }
    if !out.is_empty() {
        out.push('\n');
    }
    PgPrelude { sql: out }
}

/// `SELECT count(*)` of a table plus its live column count, as
/// `(rows, columns)`: a PostgreSQL table with no columns is legal and can
/// hold rows, which the dump restores as that many empty rows.
pub fn pg_zero_column_rows_sql(db: DatabaseType, schema: &str, table: &str) -> String {
    let qualified = format!(
        "{}.{}",
        db.quote_identifier(schema),
        db.quote_identifier(table)
    );
    format!(
        "SELECT count(*)::bigint AS zero_column_rows, (SELECT count(*) FROM pg_catalog.pg_attribute a \
         WHERE a.attrelid = {}::regclass AND a.attnum > 0 AND NOT a.attisdropped)::bigint AS live_columns FROM {qualified}",
        db.string_literal(&qualified)
    )
}

/// The rows of a table with no columns: `INSERT INTO t SELECT FROM
/// generate_series(1, n);` (an INSERT with no column list and no values,
/// one empty row per series row), under a comment saying so. Nothing for
/// an empty table.
pub fn pg_zero_column_insert(db: DatabaseType, schema: &str, table: &str, rows: u64) -> String {
    let qualified = format!(
        "{}.{}",
        db.quote_identifier(schema),
        db.quote_identifier(table)
    );
    if rows == 0 {
        return format!("-- {qualified} has no columns and no rows\n");
    }
    format!(
        "-- {qualified} has no columns: its {rows} row(s) are restored as empty rows\n\
         INSERT INTO {qualified} SELECT FROM generate_series(1, {rows});\n"
    )
}

fn cell_text(cell: Option<&CellValue>) -> Option<String> {
    match cell? {
        CellValue::String(s) => Some(s.clone()),
        CellValue::I64(n) => Some(n.to_string()),
        _ => None,
    }
}

fn cell_number(cell: Option<&CellValue>) -> Option<f64> {
    match cell? {
        CellValue::F64(v) => Some(*v),
        CellValue::I64(n) => Some(*n as f64),
        CellValue::String(s) => s.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> CellValue {
        CellValue::String(v.into())
    }

    #[test]
    fn engine_schemas_per_engine() {
        use DatabaseType as D;
        for schema in [
            "pg_catalog",
            "information_schema",
            "pg_toast",
            "pg_toast_temp_1",
            "pg_temp_3",
        ] {
            assert!(is_engine_schema(D::Postgres, schema), "{schema}");
        }
        assert!(is_engine_schema(D::CockroachDb, "crdb_internal"));
        assert!(!is_engine_schema(D::Postgres, "public"));
        assert!(!is_engine_schema(D::Postgres, "sales"));
        assert!(is_engine_schema(D::SqlServer, "sys"));
        assert!(is_engine_schema(D::SqlServer, "INFORMATION_SCHEMA"));
        assert!(!is_engine_schema(D::SqlServer, "dbo"));
        for schema in ["mysql", "sys", "performance_schema", "information_schema"] {
            assert!(is_engine_schema(D::MySql, schema), "{schema}");
            assert!(is_engine_schema(D::MariaDb, schema), "{schema}");
        }
        assert!(!is_engine_schema(D::MySql, "shop"));
        assert!(is_engine_schema(D::ClickHouse, "system"));
        assert!(is_engine_schema(D::DuckDb, "information_schema"));
        assert!(!is_engine_schema(D::DuckDb, "main"));
        assert!(is_engine_schema(D::Sqlite, "temp"));
        assert!(!is_engine_schema(D::Sqlite, "main"));
    }

    #[test]
    fn dump_schemas_drop_engine_schemas_unless_asked_for() {
        let listed = || {
            vec![
                "information_schema".to_string(),
                "pg_catalog".to_string(),
                "pg_toast".to_string(),
                "public".to_string(),
                "sales".to_string(),
            ]
        };
        assert_eq!(
            dump_schemas(DatabaseType::Postgres, "app", listed(), None),
            vec!["public", "sales"]
        );
        let asked = vec!["pg_catalog".to_string()];
        assert_eq!(
            dump_schemas(DatabaseType::Postgres, "app", listed(), Some(&asked)),
            vec!["pg_catalog"]
        );
        // MySQL's schema is the database: dumping `mysql` itself is a choice.
        assert_eq!(
            dump_schemas(DatabaseType::MySql, "mysql", vec!["mysql".into()], None),
            vec!["mysql"]
        );
        assert!(dump_schemas(DatabaseType::MySql, "shop", vec!["sys".into()], None).is_empty());
        assert_eq!(
            dump_schemas(
                DatabaseType::Sqlite,
                "main",
                vec!["main".into(), "temp".into(), "main".into()],
                None
            ),
            vec!["main"]
        );
    }

    #[test]
    fn engine_owned_sql_reads_extension_and_ms_shipped_objects() {
        let pg = engine_owned_objects_sql(DatabaseType::Postgres).unwrap();
        assert!(pg.contains("deptype = 'e'"), "{pg}");
        assert!(pg.contains("pg_catalog.pg_proc"), "{pg}");
        let tds = engine_owned_objects_sql(DatabaseType::SqlServer).unwrap();
        assert!(tds.contains("is_ms_shipped = 1"), "{tds}");
        assert!(engine_owned_objects_sql(DatabaseType::Sqlite).is_none());
        assert!(engine_owned_objects_sql(DatabaseType::CockroachDb).is_none());
        let labels = engine_owned_labels(&[
            vec![s("public"), s("spatial_ref_sys")],
            vec![s("dbo"), s("dt_properties")],
            vec![CellValue::Null, s("orphan")],
        ]);
        assert_eq!(
            labels.into_iter().collect::<Vec<_>>(),
            vec!["dbo.dt_properties", "public.spatial_ref_sys"]
        );
    }

    #[test]
    fn pg_user_type_sql_orders_enum_labels_by_sort_order() {
        assert!(PG_USER_TYPES_SQL.contains("e.enumsortorder"));
        assert!(PG_USER_TYPES_SQL.contains("deptype = 'e'"));
    }

    fn mood() -> PgUserType {
        PgUserType {
            schema: "sales".into(),
            name: "mood".into(),
            kind: PgTypeKind::Enum,
            parts: vec!["happy".into(), "sad".into()],
        }
    }

    #[test]
    fn prelude_creates_non_public_schemas_then_types() {
        let schemas = vec!["public".to_string(), "sales".to_string()];
        let types = [mood()];
        let prelude = pg_structure_prelude(
            DatabaseType::Postgres,
            PgPreludeParts {
                schemas: &schemas,
                types: &types,
                ..PgPreludeParts::default()
            },
        );
        assert_eq!(
            prelude.sql,
            "CREATE SCHEMA IF NOT EXISTS \"sales\";\nCREATE TYPE \"sales\".\"mood\" AS ENUM ('happy', 'sad');\n\n"
        );
        let public = vec!["public".to_string()];
        let empty = pg_structure_prelude(
            DatabaseType::Postgres,
            PgPreludeParts {
                schemas: &public,
                drop: true,
                ..PgPreludeParts::default()
            },
        );
        assert_eq!(empty, PgPrelude::default());
    }

    /// A type in use cannot be dropped: the objects go first (the caller
    /// orders them, dependents first), then the sequences, then the type;
    /// then everything is created again, extensions before the types.
    #[test]
    fn prelude_drops_objects_then_sequences_then_types_and_never_extensions() {
        let drops = vec![
            r#"DROP VIEW IF EXISTS "sales"."happy";"#.to_string(),
            r#"DROP TABLE IF EXISTS "sales"."orders";"#.to_string(),
            r#"DROP TABLE IF EXISTS "sales"."customers";"#.to_string(),
        ];
        let extensions = vec![
            PgExtension {
                name: "citext".into(),
                schema: "public".into(),
            },
            PgExtension {
                name: "postgis".into(),
                schema: "gis".into(),
            },
        ];
        let sequences = vec![standalone_sequence()];
        let types = [mood()];
        let schemas = vec!["sales".to_string()];
        let prelude = pg_structure_prelude(
            DatabaseType::Postgres,
            PgPreludeParts {
                schemas: &schemas,
                extensions: &extensions,
                types: &types,
                sequences: &sequences,
                object_drops: &drops,
                drop: true,
                routines: true,
            },
        );
        let lines: Vec<&str> = prelude.sql.lines().collect();
        assert_eq!(
            lines,
            vec![
                "SET check_function_bodies = false;",
                r#"DROP VIEW IF EXISTS "sales"."happy";"#,
                r#"DROP TABLE IF EXISTS "sales"."orders";"#,
                r#"DROP TABLE IF EXISTS "sales"."customers";"#,
                r#"DROP SEQUENCE IF EXISTS "sales"."ticket_numbers";"#,
                r#"DROP TYPE IF EXISTS "sales"."mood";"#,
                r#"CREATE SCHEMA IF NOT EXISTS "sales";"#,
                r#"CREATE SCHEMA IF NOT EXISTS "gis";"#,
                r#"CREATE EXTENSION IF NOT EXISTS "citext" WITH SCHEMA "public";"#,
                r#"CREATE EXTENSION IF NOT EXISTS "postgis" WITH SCHEMA "gis";"#,
                r#"CREATE TYPE "sales"."mood" AS ENUM ('happy', 'sad');"#,
                r#"CREATE SEQUENCE IF NOT EXISTS "sales"."ticket_numbers" AS bigint INCREMENT BY 10 MINVALUE 1 MAXVALUE 9223372036854775807 START WITH 100 CACHE 1 NO CYCLE;"#,
                "",
            ]
        );
        assert!(!prelude.sql.contains("DROP EXTENSION"));
    }

    fn standalone_sequence() -> PgSequence {
        PgSequence {
            schema: "sales".into(),
            name: "ticket_numbers".into(),
            type_name: "bigint".into(),
            start: "100".into(),
            increment: "10".into(),
            min: "1".into(),
            max: "9223372036854775807".into(),
            cache: "1".into(),
            cycle: false,
            last_value: Some("130".into()),
            readable: true,
            owner: None,
            as_serial: false,
        }
    }

    #[test]
    fn extensions_parse_without_plpgsql() {
        let rows = vec![
            vec![s("citext"), s("public")],
            vec![s("plpgsql"), s("pg_catalog")],
            vec![s("pgcrypto"), s("public")],
            vec![CellValue::Null, s("public")],
        ];
        let names: Vec<String> = parse_pg_extensions(&rows)
            .into_iter()
            .map(|e| e.create_sql(DatabaseType::Postgres))
            .collect();
        assert_eq!(
            names,
            vec![
                r#"CREATE EXTENSION IF NOT EXISTS "citext" WITH SCHEMA "public";"#,
                r#"CREATE EXTENSION IF NOT EXISTS "pgcrypto" WITH SCHEMA "public";"#,
            ]
        );
        assert!(PG_EXTENSIONS_SQL.contains("pg_extension"));
        assert!(PG_EXTENSIONS_SQL.contains("<> 'plpgsql'"));
    }

    fn sequence_row(
        name: &str,
        last: CellValue,
        owner: Option<(&str, &str)>,
        serial: i64,
    ) -> Vec<CellValue> {
        let i = CellValue::I64;
        let opt = |v: Option<&str>| v.map(s).unwrap_or(CellValue::Null);
        vec![
            s("sales"),
            s(name),
            s("integer"),
            s("1"),
            s("1"),
            s("1"),
            s("2147483647"),
            s("1"),
            i(0),
            last,
            i(1),
            opt(owner.map(|_| "sales")),
            opt(owner.map(|(table, _)| table)),
            opt(owner.map(|_| "id")),
            opt(owner.map(|(_, kind)| kind)),
            i(serial),
        ]
    }

    /// A serial's and an identity column's sequences come with their
    /// table; anything else is created by the dump, owned columns get
    /// OWNED BY, and every used sequence is set back to its value.
    #[test]
    fn sequences_parse_and_render() {
        let rows = vec![
            sequence_row(
                "defaults_only_id_seq",
                s("1"),
                Some(("defaults_only", "a")),
                1,
            ),
            sequence_row("people_id_seq", s("3"), Some(("people", "i")), 0),
            sequence_row("odd_seq", CellValue::Null, Some(("tickets", "a")), 0),
            sequence_row("loose", s("41"), None, 0),
            vec![CellValue::Null, s("orphan")],
        ];
        let seqs = parse_pg_sequences(&rows);
        assert_eq!(seqs.len(), 4);
        let db = DatabaseType::Postgres;
        let explicit: Vec<String> = seqs
            .iter()
            .filter(|q| q.is_explicit())
            .map(PgSequence::label)
            .collect();
        assert_eq!(explicit, vec!["sales.odd_seq", "sales.loose"]);
        assert_eq!(
            seqs[0].setval_sql(db).unwrap(),
            r#"SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence('"sales"."defaults_only"', 'id'), 1, true);"#
        );
        assert_eq!(
            seqs[1].setval_sql(db).unwrap(),
            r#"SELECT pg_catalog.setval(pg_catalog.pg_get_serial_sequence('"sales"."people"', 'id'), 3, true);"#
        );
        assert_eq!(seqs[2].setval_sql(db), None, "never used: nothing to set");
        assert_eq!(
            seqs[2].owned_by_sql(db).unwrap(),
            r#"ALTER SEQUENCE "sales"."odd_seq" OWNED BY "sales"."tickets"."id";"#
        );
        assert_eq!(seqs[1].owned_by_sql(db), None, "identity owns its own");
        assert_eq!(
            seqs[3].setval_sql(db).unwrap(),
            r#"SELECT pg_catalog.setval('"sales"."loose"', 41, true);"#
        );
        assert_eq!(seqs[3].owned_by_sql(db), None);
        let sql = pg_sequences_sql();
        assert!(sql.contains("pg_catalog.pg_sequence s"), "{sql}");
        assert!(sql.contains("relname || '_' ||"), "{sql}");
        // Fixtures route the engine-owned query by this text.
        assert!(!sql.contains("deptype = 'e'"), "{sql}");
    }

    #[test]
    fn dependencies_mark_matviews_and_relation_routines() {
        let rows = vec![
            vec![s("sales"), s("happy"), s("v"), s("sales"), s("people")],
            vec![
                s("sales"),
                s("counts"),
                s("m"),
                CellValue::Null,
                CellValue::Null,
            ],
            vec![s("sales"), s("a_names"), s("v"), s("sales"), s("happy")],
            vec![s("sales"), s("named"), s("f"), s("sales"), s("people")],
            vec![
                s("sales"),
                s("happy"),
                s("v"),
                CellValue::Null,
                CellValue::Null,
            ],
        ];
        let deps = parse_pg_dependencies(&rows);
        assert!(deps.matviews.contains("sales.counts"));
        assert!(!deps.matviews.contains("sales.happy"));
        assert!(deps.relation_routines.contains("sales.named"));
        assert!(
            deps.edges
                .contains(&("sales.a_names".to_string(), "sales.happy".to_string()))
        );
        assert_eq!(deps.edges.len(), 3);
    }

    #[test]
    fn dependency_order_puts_dependencies_first_and_keeps_the_default_otherwise() {
        let items: Vec<String> = ["v_a", "v_b", "v_c", "f_x"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let pairs = |list: &[(&str, &str)]| -> BTreeSet<(String, String)> {
            list.iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect()
        };
        let edges = pairs(&[
            ("v_a", "v_c"),
            ("v_c", "f_x"),
            ("v_b", "outside"),
            ("v_b", "v_b"),
        ]);
        let order: Vec<&str> = dependency_order(&items, &edges)
            .into_iter()
            .map(|i| items[i].as_str())
            .collect();
        assert_eq!(order, vec!["v_b", "f_x", "v_c", "v_a"]);
        // A cycle still yields every item once.
        let cycle = pairs(&[("v_a", "v_b"), ("v_b", "v_a")]);
        assert_eq!(dependency_order(&items[..2], &cycle), vec![0, 1]);
    }

    #[test]
    fn zero_column_rows_are_restored_with_an_insert_that_has_no_column_list() {
        let db = DatabaseType::Postgres;
        assert_eq!(
            pg_zero_column_insert(db, "sales", "no_cols", 2),
            "-- \"sales\".\"no_cols\" has no columns: its 2 row(s) are restored as empty rows\nINSERT INTO \"sales\".\"no_cols\" SELECT FROM generate_series(1, 2);\n"
        );
        assert!(!pg_zero_column_insert(db, "sales", "no_cols", 0).contains("INSERT"));
        let sql = pg_zero_column_rows_sql(db, "sa'les", "no_cols");
        assert!(sql.contains(r#"'"sa''les"."no_cols"'::regclass"#), "{sql}");
        assert!(sql.contains(r#"FROM "sa'les"."no_cols""#), "{sql}");
    }

    /// Labels arrive in any order; `enumsortorder` (a float, so a label
    /// added with `ADD VALUE … BEFORE` sorts between two others) decides.
    #[test]
    fn enum_labels_follow_sort_order_and_types_follow_creation_order() {
        let rows = vec![
            vec![
                s("sales"),
                s("money_pos"),
                s("d"),
                s("numeric(12,2) NOT NULL CONSTRAINT positive CHECK ((VALUE > (0)::numeric))"),
                CellValue::F64(0.0),
            ],
            vec![s("sales"), s("mood"), s("e"), s("sad"), CellValue::F64(3.0)],
            vec![
                s("sales"),
                s("mood"),
                s("e"),
                s("happy"),
                CellValue::F64(1.0),
            ],
            vec![s("sales"), s("mood"), s("e"), s("it's ok"), s("1.5")],
            vec![
                s("public"),
                s("pair"),
                s("c"),
                s("b text"),
                CellValue::F64(2.0),
            ],
            vec![
                s("public"),
                s("pair"),
                s("c"),
                s("a integer"),
                CellValue::F64(1.0),
            ],
            vec![s("public"), s("odd"), s("x"), s("?"), CellValue::F64(1.0)],
        ];
        let types = parse_pg_user_types(&rows);
        let db = DatabaseType::Postgres;
        let created: Vec<String> = types.iter().map(|t| t.create_sql(db)).collect();
        assert_eq!(
            created,
            vec![
                r#"CREATE TYPE "sales"."mood" AS ENUM ('happy', 'it''s ok', 'sad');"#,
                r#"CREATE DOMAIN "sales"."money_pos" AS numeric(12,2) NOT NULL CONSTRAINT positive CHECK ((VALUE > (0)::numeric));"#,
                r#"CREATE TYPE "public"."pair" AS (a integer, b text);"#,
            ]
        );
        let dropped: Vec<String> = types.iter().map(|t| t.drop_sql(db)).collect();
        assert_eq!(
            dropped,
            vec![
                r#"DROP TYPE IF EXISTS "sales"."mood";"#,
                r#"DROP DOMAIN IF EXISTS "sales"."money_pos";"#,
                r#"DROP TYPE IF EXISTS "public"."pair";"#,
            ]
        );
    }
}
