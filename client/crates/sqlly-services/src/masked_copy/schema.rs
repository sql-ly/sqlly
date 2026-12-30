//! What a run needs to know about a database, read from its catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use sqlly_core::{CellValue, ConnectionProfile, MaskingOverrides, StudioError, StudioResult};

use super::engine::CopyEngine;
use super::rights::Rights;
use super::session::Session;
use crate::datacompare::proof::catalog::{hidden_sql, sight_sql};
use crate::datacompare::proof::types::Dialect;
use crate::masking::{MaskingRules, same_name, table_column_is_masked};
use crate::mcp::rules::FileRules;

/// A table by schema and name. MySQL and SQLite tables have an empty schema:
/// there the schema is the database itself, which differs between the source
/// and the target.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct TableId {
    pub schema: String,
    pub name: String,
}

impl TableId {
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
        }
    }
}

impl fmt::Display for TableId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.schema.is_empty() {
            f.write_str(&self.name)
        } else if self.schema.contains(['.', '"']) {
            // `a.b` + `c` and `a` + `b.c` have to stay two different tables.
            write!(f, "\"{}\".{}", self.schema.replace('"', "\"\""), self.name)
        } else {
            write!(f, "{}.{}", self.schema, self.name)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TypeClass {
    Integer,
    Decimal,
    Float,
    Bool,
    Text,
    Date,
    DateTime,
    Time,
    Uuid,
    Binary,
    Json,
    Xml,
    /// Enums, spatial types, arrays and anything else with its own syntax.
    Other,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Column {
    pub name: String,
    /// The engine's type name, lower case and without length.
    pub sql_type: String,
    pub class: TypeClass,
    pub max_chars: Option<usize>,
    /// Largest value an integer column holds.
    pub max_integer: Option<i64>,
    pub nullable: bool,
    /// The server hands out values for it (identity, auto-increment, serial).
    pub identity: bool,
    /// The server owns the value (computed, generated, row version).
    pub server_managed: bool,
    pub has_default: bool,
    /// Part of a unique index or key, alone or with other columns.
    pub unique: bool,
    /// The only values the type or a simple check constraint allows.
    pub allowed: Vec<String>,
    /// A check constraint mentions this column.
    pub checked: bool,
    /// Text only: values that differ by case are different values here.
    pub case_sensitive: bool,
    /// Text only: spaces at the end do not count when values are compared.
    pub pads: bool,
    /// The result grids hide it: a mask rule of the connection or the app
    /// names it. Copies do not apply that mask, they only point it out.
    pub display_masked: bool,
    /// SQL Server: this login gets a masked text in place of the value.
    pub value_hidden: bool,
}

impl Column {
    pub fn new(name: impl Into<String>, sql_type: impl Into<String>, class: TypeClass) -> Self {
        Self {
            name: name.into(),
            sql_type: sql_type.into(),
            class,
            max_chars: None,
            max_integer: None,
            nullable: true,
            identity: false,
            server_managed: false,
            has_default: false,
            unique: false,
            allowed: Vec::new(),
            checked: false,
            case_sensitive: class == TypeClass::Text,
            pads: false,
            display_masked: false,
            value_hidden: false,
        }
    }

    pub fn base_type(&self) -> &str {
        &self.sql_type
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Trigger {
    pub name: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Table {
    pub id: TableId,
    pub columns: Vec<Column>,
    /// The primary key, or a unique key over NOT NULL columns when there is
    /// none. Empty when a row cannot be addressed.
    pub key: Vec<String>,
    /// The columns of every unique index, the primary key included.
    pub unique_keys: Vec<UniqueKey>,
    pub triggers: Vec<Trigger>,
    /// PostgreSQL: other tables inherit from this one, and reading it returns
    /// their rows as well.
    pub inherited: bool,
    /// PostgreSQL: row-level security applies to this login.
    pub rows_hidden: bool,
    /// SQL Server: the filters of the security policies on this table. The
    /// server does not say whether they hide rows from this login.
    pub row_policy: Option<String>,
    /// The server keeps earlier versions of its rows, which are not copied.
    pub versioned: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct UniqueKey {
    pub columns: Vec<String>,
    /// Only some rows, or an expression over the columns.
    pub partial: bool,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns.iter().find(|column| column.name == name)
    }

    /// The columns a copy writes, in table order.
    pub fn copied_columns(&self) -> impl Iterator<Item = &Column> {
        self.columns.iter().filter(|column| !column.server_managed)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Relationship {
    pub name: String,
    pub child: TableId,
    pub child_columns: Vec<String>,
    pub parent: TableId,
    pub parent_columns: Vec<String>,
    /// A foreign key in the database, as opposed to one declared in the plan.
    pub enforced: bool,
    /// Declared relationships only: the child rows it applies to.
    pub condition: Option<String>,
    /// PostgreSQL: the constraint's own deferral settings, put back afterwards.
    pub deferrable: bool,
    pub deferred: bool,
    /// SQL Server: switched on, and known to hold for every row.
    pub enabled: bool,
    pub trusted: bool,
    /// `ON DELETE RESTRICT`: a parent cannot go before its children, not even
    /// inside a transaction that removes both.
    pub restrict: bool,
}

impl Relationship {
    /// `child(columns) -> parent(columns)`: stable across servers that name
    /// constraints differently, and readable in a plan file.
    pub fn key(&self) -> String {
        format!(
            "{}({}) -> {}({})",
            self.child,
            self.child_columns.join(","),
            self.parent,
            self.parent_columns.join(",")
        )
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct DatabaseSchema {
    pub engine: CopyEngine,
    pub tables: BTreeMap<TableId, Table>,
    pub relationships: Vec<Relationship>,
    /// Lowercase names of the functions this database defines, its extensions
    /// included. What they do cannot be told from a call.
    pub functions: BTreeSet<String>,
    pub unknowns: Unknowns,
    /// SQL Server: who the server says we are, as user and as login. What it
    /// hides depends on that.
    pub login: String,
}

/// What could not be found out about a database.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Unknowns {
    /// Whether the server hides tables, rows or values from this login.
    pub hiding: bool,
    /// The app's display masks: their file is there but cannot be read.
    pub display_masks: bool,
    /// Whether MySQL or MariaDB leaves out triggers without saying so.
    pub triggers: bool,
    /// The same for procedures and functions.
    pub routines: bool,
}

impl DatabaseSchema {
    pub fn table_named(&self, name: &str) -> Option<&Table> {
        self.tables
            .values()
            .find(|table| table.id.to_string() == name)
    }

    /// The source as a plan needs it: its tables, and which columns the
    /// connection's result grids hide.
    pub async fn load_source(
        session: &mut Session,
        profile: &ConnectionProfile,
    ) -> StudioResult<Self> {
        let mut schema = Self::load(session).await?;
        let app = FileRules::readable_masking();
        schema.unknowns.display_masks = app.is_none();
        schema.mark_display_masks(&app.unwrap_or_default(), &profile.masking);
        Ok(schema)
    }

    /// Marks the columns that a saved display mask names. A connection's own
    /// exemption wins, and nothing is masked while masking is switched off, as
    /// in the grids.
    pub fn mark_display_masks(&mut self, app: &MaskingRules, own: &MaskingOverrides) {
        for table in self.tables.values_mut() {
            for column in &mut table.columns {
                column.display_masked = table_column_is_masked(
                    app,
                    own,
                    Some(table.id.schema.as_str()).filter(|name| !name.is_empty()),
                    &table.id.name,
                    &column.name,
                );
            }
        }
    }

    /// Marks what the server keeps from this login, and tables with a history.
    async fn mark_hidden(&mut self, session: &mut Session) -> StudioResult<()> {
        let dialect = match self.engine {
            CopyEngine::SqlServer => Dialect::SqlServer,
            CopyEngine::Postgres => Dialect::Postgres,
            CopyEngine::MySql => Dialect::MySql,
            CopyEngine::Sqlite => return Ok(()),
        };
        let mut policies = false;
        for sql in hidden_sql(dialect, &[]) {
            for row in known(session, &sql, &mut self.unknowns).await? {
                let id = TableId::new(text(row.get(1)), text(row.get(2)));
                let Some(table) = self.tables.get_mut(&id) else {
                    continue;
                };
                if text(row.first()) == "mask" {
                    let name = text(row.get(3));
                    for column in table.columns.iter_mut().filter(|c| c.name == name) {
                        column.value_hidden = true;
                    }
                } else if dialect == Dialect::SqlServer {
                    policies = true;
                    table.row_policy = Some(String::new());
                } else {
                    table.rows_hidden = true;
                }
            }
        }
        if policies {
            for row in session.query(TDS_FILTERS).await? {
                let id = TableId::new(text(row.first()), text(row.get(1)));
                if let Some(filters) = self
                    .tables
                    .get_mut(&id)
                    .and_then(|table| table.row_policy.as_mut())
                {
                    filters.push_str(&text(row.get(2)));
                    filters.push('\n');
                }
            }
        }
        if dialect == Dialect::SqlServer
            && let Some(sql) = sight_sql(dialect, &[], false)
        {
            // Without this right the server lists no policy, and does not say
            // that it left one out.
            let answer = known(session, &sql, &mut self.unknowns).await?;
            let sees = answer
                .first()
                .is_some_and(|row| number(row.first()) == Some(0) && number(row.get(1)) == Some(1));
            self.unknowns.hiding |= !sees;
            let who = session.query(TDS_LOGIN).await?;
            let who = who.first().map(Vec::as_slice).unwrap_or_default();
            self.login = serde_json::json!([text(who.first()), text(who.get(1))]).to_string();
        }
        if dialect == Dialect::MySql {
            let rights = Rights::load(session).await?;
            self.unknowns.triggers = !rights.all_triggers();
            self.unknowns.routines = !rights.all_routines();
            let who = session.query("SELECT CURRENT_USER()").await?;
            self.login = text(who.first().and_then(|row| row.first()));
        }
        let versioned = match dialect {
            Dialect::SqlServer => TDS_VERSIONED,
            Dialect::MySql => MYSQL_VERSIONED,
            _ => return Ok(()),
        };
        for row in session.query(versioned).await? {
            let id = TableId::new(text(row.first()), text(row.get(1)));
            if let Some(table) = self.tables.get_mut(&id) {
                table.versioned = true;
            }
        }
        Ok(())
    }

    pub async fn load(session: &mut Session) -> StudioResult<Self> {
        let engine = session.engine();
        let mut schema = match engine {
            CopyEngine::Sqlite => load_sqlite(session).await?,
            _ => load_catalog(session).await?,
        };
        schema.mark_hidden(session).await?;
        for relationship in &schema.relationships {
            // A parent whose referenced columns the catalog did not report
            // would make every later step guess.
            debug_assert_eq!(
                relationship.child_columns.len(),
                relationship.parent_columns.len()
            );
        }
        let tables = &schema.tables;
        schema.relationships.retain(|relationship| {
            tables.contains_key(&relationship.child) && tables.contains_key(&relationship.parent)
        });
        schema
            .relationships
            .sort_by_key(|relationship| (relationship.key(), relationship.name.clone()));
        Ok(schema)
    }
}

/// The rows of a query about what is hidden. A server that refuses the
/// question leaves it open.
async fn known(
    session: &mut Session,
    sql: &str,
    unknowns: &mut Unknowns,
) -> StudioResult<Vec<Vec<CellValue>>> {
    match session.query(sql).await {
        Ok(rows) => Ok(rows),
        // Before SQL Server 2016 there is no such view, and nothing to hide.
        Err(error) if session.engine() == CopyEngine::SqlServer && has_code(&error, &["208"]) => {
            Ok(Vec::new())
        }
        Err(error) if session.engine() == CopyEngine::SqlServer && refused(&error) => {
            unknowns.hiding = true;
            Ok(Vec::new())
        }
        Err(error) => Err(error),
    }
}

pub(super) fn text(value: Option<&CellValue>) -> String {
    match value {
        Some(CellValue::String(text)) => text.clone(),
        Some(CellValue::I64(number)) => number.to_string(),
        Some(CellValue::Bool(flag)) => i64::from(*flag).to_string(),
        Some(CellValue::Bytes(bytes)) => String::from_utf8_lossy(bytes).into_owned(),
        Some(CellValue::F64(number)) => number.to_string(),
        Some(CellValue::Null) | None => String::new(),
    }
}

pub(super) fn number(value: Option<&CellValue>) -> Option<i64> {
    match value {
        Some(CellValue::I64(number)) => Some(*number),
        Some(CellValue::Bool(flag)) => Some(i64::from(*flag)),
        Some(CellValue::String(text)) => text.trim().parse().ok(),
        Some(CellValue::F64(number)) => Some(*number as i64),
        _ => None,
    }
}

fn flag(value: Option<&CellValue>) -> bool {
    match value {
        Some(CellValue::Bytes(bytes)) => bytes.iter().any(|byte| *byte != 0),
        Some(CellValue::String(text)) => {
            matches!(
                text.to_ascii_lowercase().as_str(),
                "t" | "true" | "yes" | "1"
            )
        }
        other => number(other).is_some_and(|value| value != 0),
    }
}

/// `sys.types` leaves out an alias type that the login has no right to, so its
/// columns go by the built-in type below it.
const TDS_COLUMNS: &str = "SELECT s.name, t.name, c.name, COALESCE(bt.name, ut.name, 'clr type'), \
CASE WHEN COALESCE(bt.name, ut.name) IN ('text', 'ntext', 'image') THEN NULL WHEN COALESCE(bt.name, ut.name) IN ('nchar','nvarchar') AND c.max_length > 0 THEN c.max_length / 2 ELSE c.max_length END, \
c.is_nullable, c.is_identity, \
CASE WHEN c.is_computed = 1 OR COALESCE(bt.name, ut.name) = 'timestamp' OR COALESCE(COLUMNPROPERTY(c.object_id, c.name, 'GeneratedAlwaysType'), 0) <> 0 THEN 1 ELSE 0 END, \
CASE WHEN c.default_object_id <> 0 THEN 1 ELSE 0 END, CAST('' AS nvarchar(10)), COALESCE(c.collation_name, '') \
FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
JOIN sys.columns c ON c.object_id = t.object_id \
LEFT JOIN sys.types ut ON ut.user_type_id = c.user_type_id \
LEFT JOIN sys.types bt ON bt.user_type_id = c.system_type_id \
WHERE t.is_ms_shipped = 0 AND COALESCE(OBJECTPROPERTY(t.object_id, 'TableTemporalType'), 0) <> 1 \
ORDER BY s.name, t.name, c.column_id";
const TDS_KEYS: &str = "SELECT s.name, t.name, CAST(i.index_id AS varchar(20)), CASE WHEN i.is_primary_key = 1 THEN 1 ELSE 0 END, c.name, ic.key_ordinal, CASE WHEN i.has_filter = 1 THEN 1 ELSE 0 END \
FROM sys.indexes i JOIN sys.tables t ON t.object_id = i.object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.is_included_column = 0 \
JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
WHERE i.is_unique = 1 AND t.is_ms_shipped = 0 ORDER BY s.name, t.name, i.index_id, ic.key_ordinal";
const TDS_FKS: &str = "SELECT fk.name, cs.name, ct.name, cc.name, ps.name, pt.name, pc.name, 0, 0, CASE WHEN fk.is_disabled = 1 THEN 0 ELSE 1 END, CASE WHEN fk.is_not_trusted = 1 THEN 0 ELSE 1 END, CAST(fk.object_id AS varchar(20)) \
FROM sys.foreign_keys fk JOIN sys.foreign_key_columns k ON k.constraint_object_id = fk.object_id \
JOIN sys.tables ct ON ct.object_id = fk.parent_object_id JOIN sys.schemas cs ON cs.schema_id = ct.schema_id \
JOIN sys.columns cc ON cc.object_id = k.parent_object_id AND cc.column_id = k.parent_column_id \
JOIN sys.tables pt ON pt.object_id = fk.referenced_object_id JOIN sys.schemas ps ON ps.schema_id = pt.schema_id \
JOIN sys.columns pc ON pc.object_id = k.referenced_object_id AND pc.column_id = k.referenced_column_id \
ORDER BY fk.object_id, k.constraint_column_id";
const TDS_TRIGGERS: &str = "SELECT s.name, t.name, tr.name, CASE WHEN tr.is_disabled = 1 THEN 0 ELSE 1 END \
FROM sys.triggers tr JOIN sys.tables t ON t.object_id = tr.parent_id JOIN sys.schemas s ON s.schema_id = t.schema_id ORDER BY 1, 2, 3";
const TDS_FILTERS: &str = "SELECT s.name, t.name, CONCAT(y.name, ' ', CAST(p.predicate_definition AS nvarchar(max))) \
FROM sys.security_predicates p JOIN sys.security_policies y ON y.object_id = p.object_id AND y.is_enabled = 1 \
JOIN sys.tables t ON t.object_id = p.target_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
WHERE p.predicate_type = 0 ORDER BY s.name, t.name, y.name, p.security_predicate_id";
const TDS_LOGIN: &str = "SELECT USER_NAME(), SUSER_SNAME()";
const TDS_VERSIONED: &str = "SELECT s.name, t.name FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id \
WHERE OBJECTPROPERTY(t.object_id, 'TableTemporalType') = 2";
const TDS_CHECKS: &str = "SELECT s.name, t.name, ck.definition FROM sys.check_constraints ck \
JOIN sys.tables t ON t.object_id = ck.parent_object_id JOIN sys.schemas s ON s.schema_id = t.schema_id \
WHERE ck.is_disabled = 0 ORDER BY 1, 2, 3";

const PG_USER: &str = "n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg\\_%' \
AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')";

fn pg_columns() -> String {
    // `pg_get_serial_sequence` fails for a table in a schema this role may not use.
    format!(
        "SELECT n.nspname::text, c.relname::text, a.attname::text, \
CASE WHEN bt.typtype = 'e' THEN 'enum' WHEN bt.typcategory = 'A' THEN 'array' ELSE format_type(bt.oid, NULL) END::text, \
(CASE WHEN bt.typname IN ('varchar', 'bpchar') THEN (CASE WHEN a.atttypmod > 4 THEN a.atttypmod WHEN t.typtypmod > 4 THEN t.typtypmod END) - 4 END)::int, \
(NOT (a.attnotnull OR t.typnotnull))::int, \
(a.attidentity <> '' OR EXISTS (SELECT 1 FROM pg_depend o JOIN pg_class q ON q.oid = o.objid AND q.relkind = 'S' WHERE o.classid = 'pg_class'::regclass AND o.refclassid = 'pg_class'::regclass AND o.refobjid = c.oid AND o.refobjsubid = a.attnum AND o.deptype IN ('a', 'i')))::int, \
(a.attgenerated <> '')::int, a.atthasdef::int, \
COALESCE((SELECT string_agg(e.enumlabel, chr(31) ORDER BY e.enumsortorder) FROM pg_enum e WHERE e.enumtypid = bt.oid), '')::text, \
(CASE bt.typname WHEN 'citext' THEN 'ci' WHEN 'bpchar' THEN 'pad' ELSE '' END)::text, \
(c.relkind = 'r' AND EXISTS (SELECT 1 FROM pg_inherits h WHERE h.inhparent = c.oid))::int \
FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace JOIN pg_attribute a ON a.attrelid = c.oid \
JOIN pg_type t ON t.oid = a.atttypid JOIN pg_type bt ON bt.oid = CASE WHEN t.typtype = 'd' THEN t.typbasetype ELSE t.oid END \
WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition AND c.relpersistence <> 't' AND a.attnum > 0 AND NOT a.attisdropped AND {PG_USER} \
ORDER BY 1, 2, a.attnum"
    )
}

fn pg_keys() -> String {
    // The dependency list names the columns of an expression index such as
    // lower(email) too; those rows carry `partial = 1` so they never serve as
    // a row key but still mark the column as unique.
    format!(
        "SELECT n.nspname::text, c.relname::text, i.indexrelid::text, i.indisprimary::int, a.attname::text, \
COALESCE(array_position(i.indkey::int2[], a.attnum), 0)::int, \
((i.indpred IS NOT NULL)::int + 2 * (i.indexprs IS NOT NULL)::int + 4 * (i.indexprs IS NOT NULL AND a.attnum <> ALL (i.indkey::int2[]))::int)::int \
FROM pg_index i JOIN pg_class c ON c.oid = i.indrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 \
WHERE i.indisunique AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND {PG_USER} \
AND (a.attnum = ANY (i.indkey::int2[]) OR EXISTS (SELECT 1 FROM pg_depend x WHERE x.classid = 'pg_class'::regclass AND x.objid = i.indexrelid AND x.refobjid = c.oid AND x.refobjsubid = a.attnum)) \
ORDER BY 1, 2, i.indexrelid, 6"
    )
}

fn pg_foreign_keys() -> String {
    format!(
        "SELECT k.conname::text, n.nspname::text, c.relname::text, ca.attname::text, pn.nspname::text, p.relname::text, pa.attname::text, \
k.condeferrable::int, k.condeferred::int, 1, 1, k.oid::text, (k.confdeltype = 'r')::int \
FROM pg_constraint k JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
JOIN pg_class p ON p.oid = k.confrelid JOIN pg_namespace pn ON pn.oid = p.relnamespace \
JOIN LATERAL unnest(k.conkey, k.confkey) WITH ORDINALITY AS u(ck, pk, ord) ON true \
JOIN pg_attribute ca ON ca.attrelid = c.oid AND ca.attnum = u.ck JOIN pg_attribute pa ON pa.attrelid = p.oid AND pa.attnum = u.pk \
WHERE k.contype = 'f' AND k.conparentid = 0 AND NOT c.relispartition AND {PG_USER} ORDER BY k.oid, u.ord"
    )
}

fn pg_triggers() -> String {
    format!(
        "SELECT n.nspname::text, c.relname::text, t.tgname::text, (t.tgenabled <> 'D')::int \
FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
WHERE NOT t.tgisinternal AND NOT c.relispartition AND {PG_USER} ORDER BY 1, 2, 3"
    )
}

fn pg_checks() -> String {
    format!(
        "SELECT n.nspname::text, c.relname::text, pg_get_constraintdef(k.oid)::text FROM pg_constraint k \
JOIN pg_class c ON c.oid = k.conrelid JOIN pg_namespace n ON n.oid = c.relnamespace \
WHERE k.contype = 'c' AND NOT c.relispartition AND {PG_USER} ORDER BY 1, 2, 3"
    )
}

const MYSQL_COLUMNS: &str = "SELECT '', c.TABLE_NAME, c.COLUMN_NAME, c.DATA_TYPE, c.CHARACTER_MAXIMUM_LENGTH, \
c.IS_NULLABLE, c.EXTRA LIKE '%auto_increment%', COALESCE(c.GENERATION_EXPRESSION, '') <> '', \
(c.COLUMN_DEFAULT IS NOT NULL), c.COLUMN_TYPE, COALESCE(c.COLLATION_NAME, '') \
FROM information_schema.COLUMNS c JOIN information_schema.TABLES t ON t.TABLE_SCHEMA = c.TABLE_SCHEMA AND t.TABLE_NAME = c.TABLE_NAME \
WHERE c.TABLE_SCHEMA = DATABASE() AND t.TABLE_TYPE IN ('BASE TABLE', 'SYSTEM VERSIONED') ORDER BY c.TABLE_NAME, c.ORDINAL_POSITION";
const MYSQL_KEYS: &str = "SELECT '', TABLE_NAME, INDEX_NAME, INDEX_NAME = 'PRIMARY', COLUMN_NAME, SEQ_IN_INDEX, SUB_PART IS NOT NULL \
FROM information_schema.STATISTICS WHERE TABLE_SCHEMA = DATABASE() AND NON_UNIQUE = 0 AND COLUMN_NAME IS NOT NULL \
ORDER BY TABLE_NAME, INDEX_NAME, SEQ_IN_INDEX";
// Constraint names are only unique per table for keys, so the table takes
// part in both the join and the grouping id.
const MYSQL_FKS: &str = "SELECT k.CONSTRAINT_NAME, '', k.TABLE_NAME, k.COLUMN_NAME, '', k.REFERENCED_TABLE_NAME, k.REFERENCED_COLUMN_NAME, \
0, 0, 1, 1, CONCAT(k.TABLE_NAME, '/', k.CONSTRAINT_NAME) \
FROM information_schema.KEY_COLUMN_USAGE k \
WHERE k.TABLE_SCHEMA = DATABASE() AND k.REFERENCED_TABLE_SCHEMA = DATABASE() \
ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION";
const MYSQL_TRIGGERS: &str = "SELECT '', EVENT_OBJECT_TABLE, TRIGGER_NAME, 1 FROM information_schema.TRIGGERS \
WHERE EVENT_OBJECT_SCHEMA = DATABASE() ORDER BY 2, 3";
const MYSQL_CHECKS: &str = "SELECT '', t.TABLE_NAME, c.CHECK_CLAUSE FROM information_schema.CHECK_CONSTRAINTS c \
JOIN information_schema.TABLE_CONSTRAINTS t ON t.CONSTRAINT_SCHEMA = c.CONSTRAINT_SCHEMA AND t.CONSTRAINT_NAME = c.CONSTRAINT_NAME \
WHERE c.CONSTRAINT_SCHEMA = DATABASE() AND t.CONSTRAINT_TYPE = 'CHECK' ORDER BY 2, 3";

/// MariaDB only.
const MYSQL_VERSIONED: &str = "SELECT '', TABLE_NAME FROM information_schema.TABLES \
WHERE TABLE_SCHEMA = DATABASE() AND TABLE_TYPE = 'SYSTEM VERSIONED'";

/// Every kind of function in `sys.objects`, CLR ones included.
const TDS_FUNCTIONS: &str =
    "SELECT DISTINCT name FROM sys.objects WHERE type IN ('FN', 'IF', 'TF', 'FS', 'FT', 'AF')";
const PG_FUNCTIONS: &str = "SELECT DISTINCT p.proname::text FROM pg_proc p JOIN pg_namespace n ON n.oid = p.pronamespace \
WHERE n.nspname NOT IN ('pg_catalog', 'information_schema')";
/// Of every database: a condition may name one in another.
const MYSQL_FUNCTIONS: &str = "SELECT DISTINCT ROUTINE_NAME FROM information_schema.ROUTINES \
WHERE ROUTINE_TYPE = 'FUNCTION' AND ROUTINE_SCHEMA <> 'sys'";

async fn load_catalog(session: &mut Session) -> StudioResult<DatabaseSchema> {
    let engine = session.engine();
    let queries: [String; 5] = match engine {
        CopyEngine::SqlServer => {
            [TDS_COLUMNS, TDS_KEYS, TDS_FKS, TDS_TRIGGERS, TDS_CHECKS].map(str::to_string)
        }
        CopyEngine::Postgres => [
            pg_columns(),
            pg_keys(),
            pg_foreign_keys(),
            pg_triggers(),
            pg_checks(),
        ],
        CopyEngine::MySql => [
            MYSQL_COLUMNS,
            MYSQL_KEYS,
            MYSQL_FKS,
            MYSQL_TRIGGERS,
            MYSQL_CHECKS,
        ]
        .map(str::to_string),
        CopyEngine::Sqlite => unreachable!("SQLite reads its catalog through pragmas"),
    };
    let [columns, keys, foreign_keys, triggers, checks] = queries;
    let columns = session.query(&columns).await?;
    let keys = session.query(&keys).await?;
    let foreign_keys = session.query(&foreign_keys).await?;
    let triggers = session.query(&triggers).await?;
    // MySQL before 8.0.16 has no CHECK_CONSTRAINTS view, and no checks.
    let checks = match session.query(&checks).await {
        Ok(rows) => rows,
        Err(error) if engine == CopyEngine::MySql && no_such_table(&error) => Vec::new(),
        Err(error) => return Err(error),
    };
    let functions = match engine {
        CopyEngine::SqlServer => TDS_FUNCTIONS,
        CopyEngine::MySql => MYSQL_FUNCTIONS,
        _ => PG_FUNCTIONS,
    };
    let functions = session.query(functions).await?;
    let mut schema = assemble(engine, &columns, &keys, &foreign_keys, &triggers, &checks);
    schema.functions = functions
        .iter()
        .map(|row| text(row.first()).to_lowercase())
        .collect();
    Ok(schema)
}

/// MySQL's "unknown table" and "table doesn't exist". Any other failure says
/// nothing about what is there.
fn no_such_table(error: &StudioError) -> bool {
    has_code(error, &["1109", "1146"])
}

/// Whether the server itself said no, as opposed to a lost connection.
fn refused(error: &StudioError) -> bool {
    matches!(error, StudioError::QueryExecutionMessage(message)
        if message.arguments().any(|(name, _)| name == "code"))
}

fn has_code(error: &StudioError, codes: &[&str]) -> bool {
    let StudioError::QueryExecutionMessage(message) = error else {
        return false;
    };
    message
        .arguments()
        .any(|(name, value)| name == "code" && codes.contains(&value))
}

type Rows = [Vec<CellValue>];

fn assemble(
    engine: CopyEngine,
    columns: &Rows,
    keys: &Rows,
    foreign_keys: &Rows,
    triggers: &Rows,
    checks: &Rows,
) -> DatabaseSchema {
    let mut tables: BTreeMap<TableId, Table> = BTreeMap::new();
    for row in columns {
        let id = TableId::new(text(row.first()), text(row.get(1)));
        let declared = text(row.get(9));
        let sql_type = text(row.get(3)).to_ascii_lowercase();
        let mut column = Column::new(
            text(row.get(2)),
            sql_type.clone(),
            type_class(engine, &sql_type, &declared),
        );
        column.max_chars = number(row.get(4))
            .filter(|length| *length > 0)
            .and_then(|length| usize::try_from(length).ok());
        column.max_integer = max_integer(&sql_type, &declared);
        column.nullable = flag(row.get(5));
        column.identity = flag(row.get(6));
        column.server_managed = flag(row.get(7));
        column.has_default = flag(row.get(8));
        (column.case_sensitive, column.pads) = compares(engine, &text(row.get(10)), column.class);
        column.allowed = match engine {
            CopyEngine::Postgres if !declared.is_empty() => {
                declared.split('\u{1f}').map(str::to_string).collect()
            }
            CopyEngine::MySql if sql_type == "enum" => quoted_strings(&declared),
            _ => Vec::new(),
        };
        tables
            .entry(id.clone())
            .or_insert_with(|| Table {
                id,
                inherited: flag(row.get(11)),
                ..Table::default()
            })
            .columns
            .push(column);
    }

    let mut unique: Indexes = BTreeMap::new();
    for row in keys {
        let id = TableId::new(text(row.first()), text(row.get(1)));
        let entry = unique
            .entry((id.clone(), text(row.get(2))))
            .or_insert_with(|| (flag(row.get(3)), flag(row.get(6)), Vec::new()));
        entry.2.push(text(row.get(4)));
        if number(row.get(6)).is_some_and(|kind| kind & 4 != 0)
            && let Some(column) = tables.get_mut(&id).and_then(|table| {
                let name = text(row.get(4));
                table.columns.iter_mut().find(|column| column.name == name)
            })
        {
            // Inside an expression, nearly always `lower(email)`. The plain
            // columns of the same index are compared as they are.
            column.case_sensitive = false;
        }
    }
    apply_unique(&mut tables, unique);

    let mut grouped: BTreeMap<String, Relationship> = BTreeMap::new();
    for row in foreign_keys {
        let relationship = grouped
            .entry(text(row.get(11)))
            .or_insert_with(|| Relationship {
                name: text(row.first()),
                child: TableId::new(text(row.get(1)), text(row.get(2))),
                child_columns: Vec::new(),
                parent: TableId::new(text(row.get(4)), text(row.get(5))),
                parent_columns: Vec::new(),
                enforced: true,
                condition: None,
                deferrable: flag(row.get(7)),
                deferred: flag(row.get(8)),
                enabled: flag(row.get(9)),
                trusted: flag(row.get(10)),
                restrict: flag(row.get(12)),
            });
        relationship.child_columns.push(text(row.get(3)));
        relationship.parent_columns.push(text(row.get(6)));
    }

    for row in triggers {
        let id = TableId::new(text(row.first()), text(row.get(1)));
        if let Some(table) = tables.get_mut(&id) {
            table.triggers.push(Trigger {
                name: text(row.get(2)),
                enabled: flag(row.get(3)),
            });
        }
    }
    for row in checks {
        let id = TableId::new(text(row.first()), text(row.get(1)));
        if let Some(table) = tables.get_mut(&id) {
            let definition = text(row.get(2));
            // A copy leaves such a check out on SQL Server, so no mask breaks it.
            if engine != CopyEngine::SqlServer || !super::write::is_screened(&definition) {
                apply_check(table, &definition);
            }
        }
    }
    DatabaseSchema {
        engine,
        tables,
        relationships: grouped.into_values().collect(),
        functions: BTreeSet::new(),
        unknowns: Unknowns::default(),
        login: String::new(),
    }
}

/// `(is primary, is partial, columns)` per unique index.
type Indexes = BTreeMap<(TableId, String), (bool, bool, Vec<String>)>;

/// Whether a text column tells values apart by case, and whether it ignores
/// spaces at the end, from its collation.
fn compares(engine: CopyEngine, collation: &str, class: TypeClass) -> (bool, bool) {
    if class != TypeClass::Text {
        return (false, false);
    }
    let name = collation.to_ascii_lowercase();
    match engine {
        CopyEngine::SqlServer => (!name.contains("_ci"), true),
        CopyEngine::MySql => (!name.ends_with("_ci"), !name.contains("_0900_")),
        CopyEngine::Postgres => (name != "ci", name == "pad"),
        CopyEngine::Sqlite => (name != "nocase", name == "rtrim"),
    }
}

fn apply_unique(tables: &mut BTreeMap<TableId, Table>, unique: Indexes) {
    let mut fallback: BTreeMap<TableId, Vec<String>> = BTreeMap::new();
    for ((id, _), (primary, partial, columns)) in unique {
        let Some(table) = tables.get_mut(&id) else {
            continue;
        };
        for column in &mut table.columns {
            if columns.contains(&column.name) {
                column.unique = true;
            }
        }
        table.unique_keys.push(UniqueKey {
            columns: columns.clone(),
            partial,
        });
        if partial {
            continue;
        }
        if primary {
            table.key = columns;
            continue;
        }
        let addressable = columns
            .iter()
            .all(|name| table.column(name).is_some_and(|column| !column.nullable));
        if addressable {
            let best = fallback.entry(id).or_insert_with(|| columns.clone());
            if columns.len() < best.len() {
                *best = columns;
            }
        }
    }
    for (id, columns) in fallback {
        if let Some(table) = tables.get_mut(&id)
            && table.key.is_empty()
        {
            table.key = columns;
        }
    }
}

fn type_class(engine: CopyEngine, sql_type: &str, declared: &str) -> TypeClass {
    let base = sql_type.split('(').next().unwrap_or(sql_type).trim();
    match base {
        "tinyint" if engine == CopyEngine::MySql && declared.starts_with("tinyint(1)") => {
            TypeClass::Bool
        }
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" => TypeClass::Integer,
        "decimal" | "numeric" | "money" | "smallmoney" => TypeClass::Decimal,
        "float" | "real" | "double" | "double precision" => TypeClass::Float,
        "bit" if engine == CopyEngine::SqlServer => TypeClass::Bool,
        "boolean" => TypeClass::Bool,
        "char" | "nchar" | "varchar" | "nvarchar" | "text" | "ntext" | "tinytext"
        | "mediumtext" | "longtext" | "character varying" | "character" | "citext" => {
            TypeClass::Text
        }
        "date" => TypeClass::Date,
        "datetime"
        | "datetime2"
        | "smalldatetime"
        | "datetimeoffset"
        | "timestamp without time zone"
        | "timestamp with time zone" => TypeClass::DateTime,
        "timestamp" if engine == CopyEngine::MySql => TypeClass::DateTime,
        "time" | "time without time zone" | "time with time zone" => TypeClass::Time,
        "uniqueidentifier" | "uuid" => TypeClass::Uuid,
        "binary" | "varbinary" | "image" | "blob" | "tinyblob" | "mediumblob" | "longblob"
        | "bytea" => TypeClass::Binary,
        "json" | "jsonb" => TypeClass::Json,
        "xml" => TypeClass::Xml,
        _ => TypeClass::Other,
    }
}

fn max_integer(sql_type: &str, declared: &str) -> Option<i64> {
    let unsigned = declared.contains("unsigned");
    Some(match sql_type {
        // SQL Server's tinyint is 0 to 255; MySQL's is signed by default.
        "tinyint" if declared.is_empty() || unsigned => 255,
        "tinyint" => 127,
        "smallint" if unsigned => 65_535,
        "smallint" => 32_767,
        "mediumint" if unsigned => 16_777_215,
        "mediumint" => 8_388_607,
        "int" | "integer" if unsigned => 4_294_967_295,
        "int" | "integer" => 2_147_483_647,
        "bigint" => i64::MAX,
        _ => return None,
    })
}

/// The `'…'` strings in a definition, with doubled quotes undone.
fn quoted_strings(definition: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut chars = definition.chars().peekable();
    while let Some(next) = chars.next() {
        if next != '\'' {
            continue;
        }
        let mut value = String::new();
        while let Some(inner) = chars.next() {
            if inner == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                } else {
                    break;
                }
            }
            value.push(inner);
        }
        found.push(value);
    }
    found
}

/// Records which columns a check constraint mentions, and reads the allowed
/// values out of the simple `column = 'a' OR column = 'b'` / `IN` shapes.
fn apply_check(table: &mut Table, definition: &str) {
    let outside = without_strings(definition);
    let words: BTreeSet<&str> = outside
        .split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|word| !word.is_empty())
        .collect();
    let mentioned: Vec<usize> = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| {
            words.iter().any(|word| same_name(word, &column.name)) || outside.contains(&column.name)
        })
        .map(|(index, _)| index)
        .collect();
    let simple = words.iter().all(|word| {
        table
            .columns
            .iter()
            .any(|column| same_name(&column.name, word))
            || matches!(
                word.to_ascii_lowercase().as_str(),
                "check"
                    | "or"
                    | "in"
                    | "any"
                    | "array"
                    | "text"
                    | "character"
                    | "varying"
                    | "bpchar"
                    | "n"
                    | "_utf8mb4"
                    | "_utf8mb3"
            )
    }) && !outside.contains(['<', '>', '!', '%', '~']);
    for index in &mentioned {
        table.columns[*index].checked = true;
    }
    // SQL Server's other names for one uniqueidentifier column. Which one is
    // not known here, and a warning too many does no harm.
    let lower = outside.to_ascii_lowercase();
    if lower.contains("rowguidcol") || lower.contains("$rowguid") {
        for column in &mut table.columns {
            column.checked |= column.sql_type == "uniqueidentifier";
        }
    }
    if let ([only], true) = (mentioned.as_slice(), simple) {
        // MySQL stores the clause with escaped quotes: `in (_utf8mb4\'a\',…)`.
        let values = quoted_strings(&definition.replace("\\'", "'"));
        let column = &mut table.columns[*only];
        if !values.is_empty() && column.allowed.is_empty() && column.class == TypeClass::Text {
            column.allowed = values;
        }
    }
}

fn without_strings(definition: &str) -> String {
    let definition = definition.replace("\\'", "'");
    let mut out = String::with_capacity(definition.len());
    let mut inside = false;
    for c in definition.chars() {
        if c == '\'' {
            inside = !inside;
            out.push(' ');
        } else if !inside {
            out.push(c);
        }
    }
    out
}

async fn load_sqlite(session: &mut Session) -> StudioResult<DatabaseSchema> {
    let engine = CopyEngine::Sqlite;
    let mut tables = BTreeMap::new();
    let mut relationships = Vec::new();
    let mut unique = BTreeMap::new();
    let listed = session
        .query(
            "SELECT name, sql FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite\\_%' ESCAPE '\\' ORDER BY name",
        )
        .await?;
    for row in &listed {
        let name = text(row.first());
        let sql = text(row.get(1));
        if sql.to_ascii_uppercase().starts_with("CREATE VIRTUAL") {
            continue;
        }
        let id = TableId::new("", name.clone());
        let argument = engine.literal(&CellValue::String(name.clone()));
        let mut table = Table {
            id: id.clone(),
            ..Table::default()
        };
        let mut primary: Vec<(i64, String)> = Vec::new();
        for info in session
            .query(&format!(
                "SELECT name, type, \"notnull\", dflt_value IS NOT NULL, pk, hidden FROM pragma_table_xinfo({argument}) ORDER BY cid"
            ))
            .await?
        {
            let column_name = text(info.first());
            let declared = text(info.get(1)).to_ascii_lowercase();
            let mut column = Column::new(
                column_name.clone(),
                declared.split('(').next().unwrap_or("").trim().to_string(),
                sqlite_class(&declared),
            );
            // SQLite does not enforce a declared length, but the engine the
            // schema was written for did, and masks should respect it.
            column.max_chars = declared
                .split_once('(')
                .filter(|_| column.class == TypeClass::Text)
                .and_then(|(_, rest)| rest.split(')').next())
                .and_then(|length| length.trim().parse().ok());
            let key_position = number(info.get(4)).unwrap_or(0);
            column.nullable = !flag(info.get(2)) && key_position == 0;
            column.has_default = flag(info.get(3));
            column.server_managed = number(info.get(5)).is_some_and(|hidden| hidden > 1);
            if column.class == TypeClass::Integer {
                column.max_integer = Some(i64::MAX);
            }
            if key_position > 0 {
                primary.push((key_position, column_name));
            }
            table.columns.push(column);
        }
        primary.sort();
        if let [(_, only)] = primary.as_slice()
            && let Some(column) = table.columns.iter_mut().find(|c| c.name == *only)
            && column.sql_type == "integer"
        {
            column.identity = true;
        }
        if !primary.is_empty() {
            unique.insert(
                (id.clone(), String::new()),
                (
                    true,
                    false,
                    primary.into_iter().map(|(_, name)| name).collect(),
                ),
            );
        }
        for index in session
            .query(&format!(
                "SELECT l.name, l.partial, i.name, i.coll, l.origin, COALESCE((SELECT m.sql FROM sqlite_master m WHERE m.type = 'index' AND m.name = l.name), '') FROM pragma_index_list({argument}) l, pragma_index_xinfo(l.name) i WHERE l.\"unique\" = 1 AND i.key = 1 ORDER BY l.name, i.seqno"
            ))
            .await?
        {
            // An expression in the index has no column name: the rest of the
            // index cannot serve as a key.
            let column = text(index.get(2));
            let (case_sensitive, pads) = compares(engine, &text(index.get(3)), TypeClass::Text);
            let sql = text(index.get(5));
            for held in &mut table.columns {
                let used = held.name == column || column.is_empty() && sql.contains(&held.name);
                if used && held.class == TypeClass::Text {
                    held.case_sensitive &= case_sensitive && !column.is_empty();
                    held.pads |= pads;
                }
            }
            if text(index.get(4)) == "pk" {
                continue;
            }
            let entry = unique
                .entry((id.clone(), text(index.first())))
                .or_insert_with(|| (false, flag(index.get(1)), Vec::new()));
            if column.is_empty() {
                entry.1 = true;
            } else {
                entry.2.push(column);
            }
        }
        let mut keys: BTreeMap<i64, Relationship> = BTreeMap::new();
        for key in session
            .query(&format!(
                "SELECT id, \"table\", \"from\", \"to\", on_delete = 'RESTRICT' FROM pragma_foreign_key_list({argument}) ORDER BY id, seq"
            ))
            .await?
        {
            let number = number(key.first()).unwrap_or(0);
            let relationship = keys.entry(number).or_insert_with(|| Relationship {
                name: format!("{name}_fk_{number}"),
                child: id.clone(),
                child_columns: Vec::new(),
                parent: TableId::new("", text(key.get(1))),
                parent_columns: Vec::new(),
                enforced: true,
                condition: None,
                deferrable: false,
                deferred: false,
                enabled: true,
                trusted: true,
                restrict: flag(key.get(4)),
            });
            relationship.child_columns.push(text(key.get(2)));
            relationship.parent_columns.push(text(key.get(3)));
        }
        relationships.extend(keys.into_values());
        for trigger in session
            .query(&format!(
                "SELECT name FROM sqlite_master WHERE type = 'trigger' AND tbl_name = {argument} COLLATE NOCASE ORDER BY name"
            ))
            .await?
        {
            table.triggers.push(Trigger {
                name: text(trigger.first()),
                enabled: true,
            });
        }
        tables.insert(id, table);
    }
    apply_unique(&mut tables, unique);
    for relationship in &mut relationships {
        // Table names are case-insensitive here, and `REFERENCES parent` with
        // no column list means the parent's primary key.
        if let Some(parent) = tables.values().find(|table| {
            table
                .id
                .name
                .eq_ignore_ascii_case(&relationship.parent.name)
        }) {
            relationship.parent = parent.id.clone();
            if relationship.parent_columns.iter().any(String::is_empty) {
                relationship.parent_columns.clone_from(&parent.key);
            }
            fold_names(&mut relationship.parent_columns, parent);
        }
        if let Some(child) = tables.get(&relationship.child) {
            fold_names(&mut relationship.child_columns, child);
        }
        if relationship.child_columns.len() != relationship.parent_columns.len() {
            return Err(StudioError::QueryExecution(format!(
                "foreign key {} does not match the key of {}",
                relationship.name, relationship.parent
            )));
        }
    }
    Ok(DatabaseSchema {
        engine,
        tables,
        relationships,
        functions: BTreeSet::new(),
        unknowns: Unknowns::default(),
        login: String::new(),
    })
}

fn fold_names(names: &mut [String], table: &Table) {
    for name in names {
        if let Some(column) = table
            .columns
            .iter()
            .find(|column| column.name.eq_ignore_ascii_case(name))
        {
            name.clone_from(&column.name);
        }
    }
}

/// SQLite's affinity rules, with the date and boolean spellings people use.
fn sqlite_class(declared: &str) -> TypeClass {
    if declared.contains("bool") {
        TypeClass::Bool
    } else if declared.contains("int") {
        TypeClass::Integer
    } else if declared.contains("json") {
        TypeClass::Json
    } else if declared.contains("datetime") || declared.contains("timestamp") {
        TypeClass::DateTime
    } else if declared.contains("date") {
        TypeClass::Date
    } else if declared.contains("uuid") || declared.contains("guid") {
        TypeClass::Uuid
    } else if ["char", "clob", "text"]
        .iter()
        .any(|t| declared.contains(t))
    {
        TypeClass::Text
    } else if declared.contains("blob") {
        TypeClass::Binary
    } else if ["real", "floa", "doub"]
        .iter()
        .any(|t| declared.contains(t))
    {
        TypeClass::Float
    } else if declared.contains("dec") || declared.contains("num") {
        TypeClass::Decimal
    } else {
        TypeClass::Text
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(value: &str) -> CellValue {
        CellValue::String(value.into())
    }
    fn n(value: i64) -> CellValue {
        CellValue::I64(value)
    }

    fn column_row(table: &str, name: &str, sql_type: &str, length: i64) -> Vec<CellValue> {
        vec![
            s("dbo"),
            s(table),
            s(name),
            s(sql_type),
            n(length),
            n(0),
            n(0),
            n(0),
            n(0),
            s(""),
        ]
    }

    #[test]
    fn only_a_missing_table_means_that_there_are_no_checks() {
        let refused = |code: &str| {
            super::super::messages::failure("errors.server_refused", &[("code", code)])
        };
        assert!(no_such_table(&refused("1109")));
        assert!(!no_such_table(&refused("1227")));
        assert!(!no_such_table(&super::super::messages::failure(
            "errors.connection_lost",
            &[]
        )));
    }

    #[test]
    fn catalog_rows_become_keys_relationships_and_checks() {
        let columns = vec![
            column_row("Orders", "TenantId", "int", 4),
            column_row("Orders", "OrderNo", "int", 4),
            column_row("Orders", "Status", "varchar", 10),
            column_row("Lines", "TenantId", "int", 4),
            column_row("Lines", "OrderNo", "int", 4),
            column_row("Lines", "Note", "nvarchar", -1),
        ];
        let keys = vec![
            vec![
                s("dbo"),
                s("Orders"),
                s("1"),
                n(1),
                s("TenantId"),
                n(1),
                n(0),
            ],
            vec![
                s("dbo"),
                s("Orders"),
                s("1"),
                n(1),
                s("OrderNo"),
                n(2),
                n(0),
            ],
        ];
        let fk = |column: &str| {
            vec![
                s("FK_Lines"),
                s("dbo"),
                s("Lines"),
                s(column),
                s("dbo"),
                s("Orders"),
                s(column),
                n(0),
                n(0),
                n(1),
                n(1),
                s("77"),
            ]
        };
        let checks = vec![vec![
            s("dbo"),
            s("Orders"),
            s("([Status]='open' OR [Status]='it''s done')"),
        ]];
        let schema = assemble(
            CopyEngine::SqlServer,
            &columns,
            &keys,
            &[fk("TenantId"), fk("OrderNo")],
            &[],
            &checks,
        );
        let orders = schema.table_named("dbo.Orders").expect("orders");
        assert_eq!(orders.key, ["TenantId", "OrderNo"]);
        assert_eq!(
            orders.column("Status").expect("status").allowed,
            ["open", "it's done"]
        );
        let lines = schema.table_named("dbo.Lines").expect("lines");
        assert!(lines.key.is_empty());
        assert_eq!(lines.column("Note").expect("note").max_chars, None);
        assert_eq!(schema.relationships.len(), 1);
        assert_eq!(
            schema.relationships[0].key(),
            "dbo.Lines(TenantId,OrderNo) -> dbo.Orders(TenantId,OrderNo)"
        );
    }

    /// The type of `Phone` is an alias that the login is not shown.
    #[test]
    fn a_column_of_a_type_that_is_not_listed_needs_a_mask_like_any_other() {
        assert!(TDS_COLUMNS.contains("LEFT JOIN sys.types ut "));
        let columns = [
            column_row("People", "Id", "int", 4),
            column_row("People", "Phone", "varchar", 20),
            column_row("People", "Place", "clr type", -1),
        ];
        let engine = CopyEngine::SqlServer;
        let schema = assemble(engine, &columns, &[], &[], &[], &[]);
        let people = schema.table_named("dbo.People").expect("people");
        let copied: Vec<&str> = people.copied_columns().map(|c| c.name.as_str()).collect();
        assert_eq!(copied, ["Id", "Phone", "Place"]);
        assert_eq!(
            people.column("Phone").expect("phone").class,
            TypeClass::Text
        );
        // Of a CLR type not even the built-in one is known.
        let problems = super::super::suggest::new_plan(&schema).check(&schema, None);
        for (column, expected) in [("Phone", "unplanned_column"), ("Place", "unreadable")] {
            assert!(
                problems.iter().any(|problem| {
                    problem.column.as_deref() == Some(column)
                        && problem
                            .message
                            .key()
                            .is_some_and(|key| key.ends_with(expected))
                }),
                "{problems:?}"
            );
        }
    }

    #[test]
    fn a_range_check_marks_the_column_but_allows_no_list() {
        let mut table = Table {
            id: TableId::new("public", "people"),
            columns: vec![
                Column::new("email", "text", TypeClass::Text),
                Column::new("status", "text", TypeClass::Text),
            ],
            key: vec![],
            ..Table::default()
        };
        apply_check(&mut table, "CHECK ((email ~~ '%@%'::text))");
        assert!(table.columns[0].checked);
        assert!(table.columns[0].allowed.is_empty());
        apply_check(
            &mut table,
            "CHECK ((status = ANY (ARRAY['a'::text, 'b'::text])))",
        );
        assert_eq!(table.columns[1].allowed, ["a", "b"]);
        assert!(!table.columns[1].nullable || table.columns[1].checked);
    }

    #[test]
    fn a_check_finds_its_column_in_any_case() {
        let mut table = Table {
            id: TableId::new("dbo", "people"),
            columns: vec![
                Column::new("СТАТУС", "nvarchar", TypeClass::Text),
                Column::new("Größe", "int", TypeClass::Integer),
                Column::new("other", "int", TypeClass::Integer),
            ],
            ..Table::default()
        };
        apply_check(&mut table, "([статус] in ('a','b'))");
        apply_check(&mut table, "([GRÖßE]>(0))");
        assert_eq!(table.columns[0].allowed, ["a", "b"]);
        let checked: Vec<bool> = table.columns.iter().map(|column| column.checked).collect();
        assert_eq!(checked, [true, true, false]);
    }

    #[test]
    fn a_check_can_name_the_row_guid_without_its_column() {
        for definition in ["([rowguidcol] IS NOT NULL)", "([$ROWGUID] IS NOT NULL)"] {
            let mut table = Table {
                id: TableId::new("dbo", "people"),
                columns: vec![
                    Column::new("g", "uniqueidentifier", TypeClass::Uuid),
                    Column::new("other", "int", TypeClass::Integer),
                ],
                ..Table::default()
            };
            apply_check(&mut table, definition);
            assert!(table.columns[0].checked, "{definition}");
            assert!(!table.columns[1].checked, "{definition}");
        }
    }

    #[test]
    fn mysql_types_keep_their_meaning() {
        assert_eq!(
            type_class(CopyEngine::MySql, "tinyint", "tinyint(1)"),
            TypeClass::Bool
        );
        assert_eq!(
            type_class(CopyEngine::MySql, "timestamp", "timestamp"),
            TypeClass::DateTime
        );
        assert_eq!(max_integer("int", "int unsigned"), Some(4_294_967_295));
        assert_eq!(max_integer("tinyint", ""), Some(255));
        assert_eq!(quoted_strings("enum('a','b''c')"), ["a", "b'c"]);
    }

    #[test]
    fn a_partial_unique_index_marks_uniqueness_but_is_not_a_row_key() {
        let id = TableId::new("", "t");
        let mut email = Column::new("email", "text", TypeClass::Text);
        email.nullable = false;
        let mut tables = BTreeMap::from([(
            id.clone(),
            Table {
                id: id.clone(),
                columns: vec![email],
                key: vec![],
                ..Table::default()
            },
        )]);
        apply_unique(
            &mut tables,
            BTreeMap::from([(
                (id.clone(), "i".into()),
                (false, true, vec!["email".into()]),
            )]),
        );
        assert!(tables[&id].columns[0].unique);
        assert!(tables[&id].key.is_empty());
    }
}
