//! What the preview and the run need to know about a table: exact column
//! types, the primary key, triggers, and foreign keys that change other
//! tables. The run loads this again and refuses if it differs from what the
//! reviewer saw.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlly_core::{CellValue, ConnectionKind, DatabaseType, SqlParam, StudioResult};

use super::dialect::{ColumnShape, ValueClass, classify};
use super::preview::Event;
use super::server_hidden::{self, RowPolicy};
use super::session::ChangeSession;
use super::{ChangeResult, refuse};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TriggerShape {
    pub name: String,
    pub on_insert: bool,
    pub on_update: bool,
    pub on_delete: bool,
    /// Replaces the statement instead of following it.
    pub instead: bool,
    /// Whether it commits. `None` when its text cannot be read.
    pub commits: Option<bool>,
}

/// A foreign key elsewhere that reacts when rows here change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cascade {
    pub constraint: String,
    /// The other table, ready to use in SQL.
    pub child_sql: String,
    /// Its schema and name, to look further from there.
    #[serde(skip)]
    pub child: (String, String),
    pub child_columns: Vec<String>,
    pub columns: Vec<String>,
    /// `CASCADE`, `SET NULL`, `SET DEFAULT`; empty when it does nothing.
    pub on_update: String,
    pub on_delete: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TableShape {
    pub schema: String,
    pub table: String,
    pub columns: Vec<ColumnShape>,
    /// Primary key columns, in key order.
    pub key: Vec<String>,
    pub triggers: Vec<TriggerShape>,
    pub cascades: Vec<Cascade>,
    /// Columns MySQL sets to the current time whenever a row changes.
    pub auto_updated: Vec<String>,
    /// This login may not be shown every trigger.
    pub hidden_triggers: bool,
    /// This login may not be shown every foreign key that refers to this
    /// table. If so, the columns one could refer to.
    pub hidden_foreign_keys: Option<Vec<String>>,
    /// Whether rows can be out of this login's sight.
    pub row_policy: RowPolicy,
    /// Foreign key checks were off before SQLLY switched them on.
    pub key_checks_were_off: bool,
    /// Foreign keys and ordinary triggers do nothing in this session.
    pub replica_role: bool,
}

impl TableShape {
    pub fn column(&self, name: &str) -> Option<&ColumnShape> {
        self.columns.iter().find(|c| c.name == name).or_else(|| {
            self.columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(name))
        })
    }

    /// Identifies the table itself. What a login may not see and how its
    /// session is set are no change of the table; the warnings tell those.
    pub fn digest(&self) -> String {
        let table = Self {
            hidden_triggers: false,
            hidden_foreign_keys: None,
            row_policy: RowPolicy::None,
            key_checks_were_off: false,
            replica_role: false,
            ..self.clone()
        };
        let bytes = serde_json::to_vec(&table).unwrap_or_default();
        hex::encode_lower(&Sha256::digest(bytes))
    }
}

pub(super) mod hex {
    pub(in super::super) fn encode_lower(bytes: &[u8]) -> String {
        super::super::dialect::hex(bytes).to_ascii_lowercase()
    }
}

pub(super) fn text(cell: Option<&CellValue>) -> Option<String> {
    match cell? {
        CellValue::Null => None,
        CellValue::Bool(b) => Some(if *b { "1" } else { "0" }.into()),
        CellValue::I64(n) => Some(n.to_string()),
        CellValue::F64(n) => Some(n.to_string()),
        CellValue::String(s) => Some(s.clone()),
        CellValue::Bytes(b) => Some(String::from_utf8_lossy(b).into_owned()),
    }
}

pub(super) fn string(row: &[CellValue], at: usize) -> String {
    text(row.get(at)).unwrap_or_default()
}

pub(super) fn flag(row: &[CellValue], at: usize) -> bool {
    matches!(
        text(row.get(at))
            .unwrap_or_default()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true" | "t" | "yes"
    )
}

pub(super) fn number(cell: Option<&CellValue>) -> Option<u64> {
    let text = text(cell)?;
    text.parse().ok().or_else(|| {
        // Some engines sum integers into a decimal.
        text.split_once('.')
            .and_then(|(whole, _)| whole.parse().ok())
    })
}

/// Stands for what a foreign key does when the server does not say it.
const UNKNOWN_ACTION: &str = "UNKNOWN ACTION";

fn action(text: &str) -> String {
    match text.to_ascii_uppercase().replace('_', " ").as_str() {
        "CASCADE" | "C" => "CASCADE",
        "SET NULL" | "N" => "SET NULL",
        "SET DEFAULT" | "D" => "SET DEFAULT",
        UNKNOWN_ACTION => UNKNOWN_ACTION,
        _ => "",
    }
    .to_string()
}

/// The names in `[schema, table]`, with the session's default schema filled in.
pub(super) async fn resolve(
    session: &mut dyn ChangeSession,
    parts: &[String],
) -> ChangeResult<(String, String)> {
    let db = session.database_type();
    let quoted: Vec<String> = parts.iter().map(|p| db.quote_identifier(p)).collect();
    let (sql, params): (&str, Vec<SqlParam>) = match db.connection_kind() {
        ConnectionKind::Tds => (
            "SELECT s.name, o.name, CASE WHEN o.type = 'U' THEN 1 ELSE 0 END \
             FROM sys.objects o JOIN sys.schemas s ON s.schema_id = o.schema_id \
             WHERE o.object_id = OBJECT_ID(@P1)",
            vec![SqlParam::String(quoted.join("."))],
        ),
        ConnectionKind::PostgresWire => (
            "SELECT n.nspname::text, c.relname::text, \
             CASE WHEN c.relkind IN ('r','p') AND NOT c.relhasrules THEN 1::int8 ELSE 0::int8 END \
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE c.oid = to_regclass($1::text)",
            vec![SqlParam::String(quoted.join("."))],
        ),
        ConnectionKind::MySqlWire => (
            "SELECT TABLE_SCHEMA, TABLE_NAME, \
             CASE WHEN TABLE_TYPE = 'BASE TABLE' AND ENGINE = 'InnoDB' THEN 1 ELSE 0 END \
             FROM information_schema.TABLES \
             WHERE TABLE_SCHEMA = COALESCE(?, DATABASE()) AND TABLE_NAME = ?",
            vec![
                match parts {
                    [schema, _] => SqlParam::String(schema.clone()),
                    _ => SqlParam::Null,
                },
                SqlParam::String(parts.last().cloned().unwrap_or_default()),
            ],
        ),
        ConnectionKind::SqliteFile => (
            "SELECT 'main', name, CASE WHEN type = 'table' AND sql NOT LIKE 'CREATE VIRTUAL%' THEN 1 ELSE 0 END \
             FROM sqlite_schema WHERE lower(name) = lower(?1) AND type IN ('table', 'view')",
            vec![SqlParam::String(parts.last().cloned().unwrap_or_default())],
        ),
        _ => (
            "SELECT schema_name, table_name, CASE WHEN temporary THEN 0 ELSE 1 END FROM duckdb_tables() \
             WHERE database_name = current_database() AND lower(table_name) = lower(?) \
             AND lower(schema_name) = lower(COALESCE(?, current_schema()))",
            vec![
                SqlParam::String(parts.last().cloned().unwrap_or_default()),
                match parts {
                    [schema, _] => SqlParam::String(schema.clone()),
                    _ => SqlParam::Null,
                },
            ],
        ),
    };
    let shown = parts.join(".");
    if db.connection_kind() == ConnectionKind::SqliteFile
        && matches!(parts, [schema, _] if !schema.eq_ignore_ascii_case("main"))
    {
        return Err(refuse(
            "services.data_change.errors.other_database",
            "Name the table as schema.table. A change request covers the connection's own database only",
        ));
    }
    let rows = session.query(sql, &params).await?;
    let Some(row) = rows.first() else {
        return Err(refuse(
            "services.data_change.errors.no_table",
            format!("There is no table {shown} in this database, or this login cannot see it"),
        )
        .with_arg("table", shown));
    };
    if !flag(row, 2) {
        return Err(refuse(
            "services.data_change.errors.not_transactional",
            format!(
                "{shown} is not an ordinary table SQLLY can lock and roll back (a view, a table with rewrite rules, or a storage engine without transactions)"
            ),
        )
        .with_arg("table", shown));
    }
    Ok((string(row, 0), string(row, 1)))
}

/// Loads the table's shape. `parts` names it with quotes already removed.
pub(super) async fn load(
    session: &mut dyn ChangeSession,
    parts: &[String],
) -> ChangeResult<TableShape> {
    let db = session.database_type();
    let (schema, table) = resolve(session, parts).await?;
    let mut shape = TableShape {
        schema,
        table,
        columns: Vec::new(),
        key: Vec::new(),
        triggers: Vec::new(),
        cascades: Vec::new(),
        auto_updated: Vec::new(),
        hidden_triggers: false,
        hidden_foreign_keys: None,
        row_policy: RowPolicy::None,
        key_checks_were_off: false,
        replica_role: false,
    };
    server_hidden::check_key_checks(session).await?;
    shape.key_checks_were_off = session.key_checks_were_off();
    server_hidden::check_masks(session, &shape.schema, &shape.table).await?;
    shape.row_policy = server_hidden::row_policy(session, &shape.schema, &shape.table).await?;
    match db.connection_kind() {
        ConnectionKind::Tds => load_tds(session, &mut shape).await?,
        ConnectionKind::PostgresWire => load_pg(session, &mut shape).await?,
        ConnectionKind::MySqlWire => load_mysql(session, &mut shape).await?,
        ConnectionKind::SqliteFile => load_sqlite(session, &mut shape).await?,
        _ => load_duckdb(session, &mut shape).await?,
    }
    shape.cascades = cascades_of(session, &shape.schema, &shape.table).await?;
    if shape.key.is_empty() {
        return Err(refuse(
            "services.data_change.errors.no_key",
            format!(
                "{} has no primary key, so SQLLY could not tell its rows apart or put them back",
                shape.table
            ),
        )
        .with_arg("table", shape.table.clone()));
    }
    for key in &shape.key {
        if shape
            .column(key)
            .is_none_or(|c| c.class == ValueClass::Unsupported)
        {
            return Err(refuse(
                "services.data_change.errors.key_type",
                format!("SQLLY cannot read the key column {key} exactly"),
            )
            .with_arg("column", key.clone()));
        }
    }
    Ok(shape)
}

/// A deleted row comes back only with the columns the server lists, and MySQL
/// and MariaDB list a login only those it has a right to. One that may read
/// `*` sees them all.
pub(super) async fn check_every_column(
    session: &mut dyn ChangeSession,
    shape: &TableShape,
) -> ChangeResult<()> {
    let db = session.database_type();
    let table = shape_table_sql(db, shape);
    let sql = match db.connection_kind() {
        ConnectionKind::Tds => format!("SELECT TOP (0) * FROM {table}"),
        ConnectionKind::MySqlWire => format!("SELECT * FROM {table} LIMIT 0"),
        // PostgreSQL lists every column, and files know no logins.
        _ => return Ok(()),
    };
    if session.query(&sql, &[]).await.is_ok() {
        return Ok(());
    }
    // A lost connection says so itself.
    session.query("SELECT 1", &[]).await?;
    Err(refuse(
        "services.data_change.errors.every_column",
        format!(
            "This login may not read every column of {}, so SQLLY could not put a deleted row back in full. Use a login that can read them all",
            shape.table
        ),
    )
    .with_arg("table", shape.table.clone()))
}

/// Refuses functions that could act or answer differently on their own. The
/// list in `statement` covers what engines ship; these were added by people.
pub(super) async fn check_functions(
    session: &mut dyn ChangeSession,
    calls: &[String],
) -> ChangeResult<()> {
    let db = session.database_type();
    if calls.is_empty() {
        return Ok(());
    }
    let marks =
        |mark: fn(usize) -> String| (1..=calls.len()).map(mark).collect::<Vec<_>>().join(", ");
    let sql = match db.connection_kind() {
        ConnectionKind::PostgresWire => format!(
            "SELECT p.proname::text, CASE WHEN COALESCE(l.lanname::text, 'internal') IN ('c', 'internal') \
             THEN 1::int8 ELSE 0::int8 END \
             FROM pg_catalog.pg_proc p LEFT JOIN pg_catalog.pg_language l ON l.oid = p.prolang \
             WHERE p.provolatile::text = 'v' AND upper(p.proname::text) IN ({})",
            marks(|n| format!("${n}::text"))
        ),
        ConnectionKind::MySqlWire => format!(
            "SELECT ROUTINE_NAME, 0 FROM information_schema.ROUTINES \
             WHERE ROUTINE_TYPE = 'FUNCTION' AND IS_DETERMINISTIC = 'NO' AND UPPER(ROUTINE_NAME) IN ({})",
            marks(|_| "?".into())
        ),
        _ => return Ok(()),
    };
    let params: Vec<SqlParam> = calls.iter().cloned().map(SqlParam::String).collect();
    for row in session.query(&sql, &params).await? {
        let name = string(&row, 0);
        if !(flag(&row, 1) && super::statement::is_known_volatile(&name)) {
            return Err(super::statement::unsupported(&format!("{name}()")));
        }
    }
    Ok(())
}

pub(super) fn table_sql(db: DatabaseType, schema: &str, table: &str) -> String {
    match db.connection_kind() {
        ConnectionKind::SqliteFile => db.quote_identifier(table),
        _ => format!(
            "{}.{}",
            db.quote_identifier(schema),
            db.quote_identifier(table)
        ),
    }
}

pub(super) fn shape_table_sql(db: DatabaseType, shape: &TableShape) -> String {
    table_sql(db, &shape.schema, &shape.table)
}

/// Folds `constraint, child schema, child table, child column, column,
/// on update, on delete` rows into cascades.
fn push_cascade(db: DatabaseType, cascades: &mut Vec<Cascade>, row: &[CellValue]) {
    let (on_update, on_delete) = (action(&string(row, 5)), action(&string(row, 6)));
    if on_update.is_empty() && on_delete.is_empty() {
        return;
    }
    let constraint = string(row, 0);
    let child = (string(row, 1), string(row, 2));
    let child_sql = table_sql(db, &child.0, &child.1);
    let (child_column, column) = (string(row, 3), string(row, 4));
    match cascades
        .iter_mut()
        .find(|c| c.constraint == constraint && c.child_sql == child_sql)
    {
        Some(known) => {
            known.child_columns.push(child_column);
            known.columns.push(column);
        }
        None => cascades.push(Cascade {
            constraint,
            child_sql,
            child,
            child_columns: vec![child_column],
            columns: vec![column],
            on_update,
            on_delete,
        }),
    }
}

/// A table and everything below it: its partitions. `to_regclass` fails for a
/// schema this login may not use, where a foreign key works all the same.
const PG_PARTS: &str = "WITH RECURSIVE parts(oid) AS (SELECT c.oid FROM pg_catalog.pg_class c \
     JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
     WHERE '\"' || replace(n.nspname::text, '\"', '\"\"') || '\".\"' || replace(c.relname::text, '\"', '\"\"') || '\"' = $1::text \
     UNION SELECT i.inhrelid FROM pg_catalog.pg_inherits i JOIN parts p ON i.inhparent = p.oid)";

/// Foreign keys that delete or change other rows when rows of this table go
/// or change.
async fn cascades_of(
    session: &mut dyn ChangeSession,
    schema: &str,
    table: &str,
) -> ChangeResult<Vec<Cascade>> {
    let db = session.database_type();
    let full = SqlParam::String(table_sql(db, schema, table));
    let (sql, params) = match db.connection_kind() {
        ConnectionKind::Tds => (
            "SELECT fk.name, SCHEMA_NAME(o.schema_id), o.name, cc.name, rc.name, \
             fk.update_referential_action_desc, fk.delete_referential_action_desc \
             FROM sys.foreign_keys fk \
             JOIN sys.foreign_key_columns k ON k.constraint_object_id = fk.object_id \
             JOIN sys.objects o ON o.object_id = fk.parent_object_id \
             JOIN sys.columns cc ON cc.object_id = k.parent_object_id AND cc.column_id = k.parent_column_id \
             JOIN sys.columns rc ON rc.object_id = k.referenced_object_id AND rc.column_id = k.referenced_column_id \
             WHERE fk.referenced_object_id = OBJECT_ID(@P1) AND fk.is_disabled = 0 \
             ORDER BY o.name, fk.name, k.constraint_column_id"
                .to_string(),
            vec![full],
        ),
        ConnectionKind::PostgresWire => {
            // A key that refers to a partitioned table has a copy for each
            // partition, known by its parent. Before version 11 none could.
            let version = session
                .query("SELECT current_setting('server_version_num')::text", &[])
                .await?;
            let copies = if number(version.first().and_then(|r| r.first())) >= Some(110_000) {
                "AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint u \
                 WHERE u.oid = c.conparentid AND u.confrelid IN (SELECT oid FROM parts)) "
            } else {
                ""
            };
            (
                format!(
                    "{PG_PARTS} SELECT c.conname::text, n.nspname::text, r.relname::text, ca.attname::text, pa.attname::text, \
                     c.confupdtype::text, c.confdeltype::text \
                     FROM pg_catalog.pg_constraint c \
                     JOIN pg_catalog.pg_class r ON r.oid = c.conrelid \
                     JOIN pg_catalog.pg_namespace n ON n.oid = r.relnamespace \
                     CROSS JOIN LATERAL unnest(c.conkey, c.confkey) WITH ORDINALITY AS k(child, parent, ord) \
                     JOIN pg_catalog.pg_attribute ca ON ca.attrelid = c.conrelid AND ca.attnum = k.child \
                     JOIN pg_catalog.pg_attribute pa ON pa.attrelid = c.confrelid AND pa.attnum = k.parent \
                     WHERE c.confrelid IN (SELECT oid FROM parts) AND c.contype = 'f' {copies}\
                     ORDER BY r.relname, c.conname, k.ord"
                ),
                vec![full],
            )
        }
        // MariaDB does not say what a key does to a login that may only read
        // the other table.
        ConnectionKind::MySqlWire => (
            "SELECT k.CONSTRAINT_NAME, k.TABLE_SCHEMA, k.TABLE_NAME, k.COLUMN_NAME, k.REFERENCED_COLUMN_NAME, \
             COALESCE(r.UPDATE_RULE, 'UNKNOWN ACTION'), COALESCE(r.DELETE_RULE, 'UNKNOWN ACTION') \
             FROM information_schema.KEY_COLUMN_USAGE k \
             LEFT JOIN information_schema.REFERENTIAL_CONSTRAINTS r \
             ON r.CONSTRAINT_SCHEMA = k.CONSTRAINT_SCHEMA AND r.CONSTRAINT_NAME = k.CONSTRAINT_NAME \
             AND r.TABLE_NAME = k.TABLE_NAME \
             WHERE k.REFERENCED_TABLE_SCHEMA = ? AND k.REFERENCED_TABLE_NAME = ? \
             ORDER BY k.TABLE_NAME, k.CONSTRAINT_NAME, k.ORDINAL_POSITION"
                .to_string(),
            vec![
                SqlParam::String(schema.to_string()),
                SqlParam::String(table.to_string()),
            ],
        ),
        ConnectionKind::SqliteFile => {
            (
                "SELECT m.name || ':' || f.id, 'main', m.name, f.\"from\", \
                 COALESCE(f.\"to\", (SELECT name FROM pragma_table_info(?1) WHERE pk = f.seq + 1)), \
                 f.on_update, f.on_delete \
                 FROM sqlite_schema m, pragma_foreign_key_list(m.name) f \
                 WHERE m.type = 'table' AND lower(f.\"table\") = lower(?1) ORDER BY m.name, f.id, f.seq"
                    .to_string(),
                vec![SqlParam::String(table.to_string())],
            )
        }
        // DuckDB's foreign keys never act on other rows.
        _ => return Ok(Vec::new()),
    };
    let mut cascades = Vec::new();
    for row in session.query(&sql, &params).await? {
        push_cascade(db, &mut cascades, &row);
    }
    Ok(cascades)
}

/// One foreign key that acts because of a change, directly or in turn.
pub(super) struct Reached {
    pub cascade: Cascade,
    pub action: String,
    /// What happens to the child's rows.
    pub event: Event,
    /// Refers to the changed table itself.
    pub direct: bool,
}

/// Follows every foreign key that acts when rows of `shape` are deleted, or
/// when `changed` columns are updated, to any depth.
pub(super) async fn reached(
    session: &mut dyn ChangeSession,
    shape: &TableShape,
    event: Event,
    changed: &[String],
) -> ChangeResult<Vec<Reached>> {
    let mut found: Vec<Reached> = Vec::new();
    let mut waiting = vec![(shape.cascades.clone(), event, changed.to_vec(), true)];
    while let Some((cascades, event, changed, direct)) = waiting.pop() {
        for cascade in cascades {
            let action = match event {
                Event::Delete => &cascade.on_delete,
                Event::Update if cascade.columns.iter().any(|c| changed.contains(c)) => {
                    &cascade.on_update
                }
                _ => continue,
            };
            if action.is_empty() {
                continue;
            }
            let action = action.clone();
            let child_event = if event == Event::Delete
                && matches!(action.as_str(), "CASCADE" | UNKNOWN_ACTION)
            {
                Event::Delete
            } else {
                Event::Update
            };
            let known = found.iter().any(|r| {
                r.cascade.child_sql == cascade.child_sql
                    && r.cascade.constraint == cascade.constraint
                    && r.event == child_event
            });
            if known {
                continue;
            }
            let next = cascades_of(session, &cascade.child.0, &cascade.child.1).await?;
            waiting.push((next, child_event, cascade.child_columns.clone(), false));
            found.push(Reached {
                cascade,
                action,
                event: child_event,
                direct,
            });
        }
    }
    Ok(found)
}

async fn load_tds(session: &mut dyn ChangeSession, shape: &mut TableShape) -> ChangeResult<()> {
    let db = session.database_type();
    let name = vec![SqlParam::String(shape_table_sql(db, shape))];
    // Without `sys.types`: it leaves out the alias types this login has no
    // right to, and a join would lose their columns. 240 is every CLR type.
    let columns = session
        .query(
            "SELECT c.name, CASE WHEN c.system_type_id = 240 THEN 'clr' ELSE TYPE_NAME(c.system_type_id) END, \
             CONVERT(int, c.max_length), CONVERT(int, c.precision), CONVERT(int, c.scale), \
             CONVERT(int, c.is_identity), \
             CASE WHEN c.is_computed = 1 OR COLUMNPROPERTY(c.object_id, c.name, 'GeneratedAlwaysType') > 0 \
             OR TYPE_NAME(c.system_type_id) = 'timestamp' THEN 1 ELSE 0 END, c.collation_name \
             FROM sys.columns c WHERE c.object_id = OBJECT_ID(@P1) ORDER BY c.column_id",
            &name,
        )
        .await?;
    for row in &columns {
        let base = string(row, 1);
        let length = string(row, 2).parse::<i64>().unwrap_or(0);
        let (precision, scale) = (string(row, 3), string(row, 4));
        let type_sql = match base.as_str() {
            "varchar" | "char" | "varbinary" | "binary" if length > 0 => {
                format!("{base}({length})")
            }
            "nvarchar" | "nchar" if length > 0 => format!("{base}({})", length / 2),
            "varchar" | "nvarchar" | "varbinary" => format!("{base}(max)"),
            "decimal" | "numeric" => format!("{base}({precision},{scale})"),
            "datetime2" | "datetimeoffset" | "time" => format!("{base}({scale})"),
            _ => base.clone(),
        };
        shape.columns.push(ColumnShape {
            name: string(row, 0),
            class: classify(db, &base),
            type_sql,
            identity: flag(row, 5),
            computed: flag(row, 6),
            charset: text(row.get(7)),
        });
    }
    shape.key = names(
        session
            .query(
                "SELECT c.name FROM sys.indexes i \
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 WHERE i.object_id = OBJECT_ID(@P1) AND i.is_primary_key = 1 AND ic.is_included_column = 0 \
                 ORDER BY ic.key_ordinal",
                &name,
            )
            .await?,
    );
    shape.triggers = tds_triggers(session, &name).await?;
    if server_hidden::tds_hides_foreign_keys(session, &shape.schema, &shape.table).await? {
        let columns = session
            .query(
                "SELECT DISTINCT c.name FROM sys.indexes i \
                 JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id \
                 JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
                 WHERE i.object_id = OBJECT_ID(@P1) AND i.is_unique = 1 AND ic.is_included_column = 0 ORDER BY c.name",
                &name,
            )
            .await?;
        shape.hidden_foreign_keys = Some(names(columns));
    }
    Ok(())
}

async fn tds_triggers(
    session: &mut dyn ChangeSession,
    name: &[SqlParam],
) -> ChangeResult<Vec<TriggerShape>> {
    let rows = session
        .query(
            "SELECT t.name, MAX(CASE WHEN e.type_desc = 'INSERT' THEN 1 ELSE 0 END), \
             MAX(CASE WHEN e.type_desc = 'UPDATE' THEN 1 ELSE 0 END), \
             MAX(CASE WHEN e.type_desc = 'DELETE' THEN 1 ELSE 0 END), \
             MAX(CONVERT(int, t.is_instead_of_trigger)), \
             OBJECT_DEFINITION(t.object_id) \
             FROM sys.triggers t JOIN sys.trigger_events e ON e.object_id = t.object_id \
             WHERE t.parent_id = OBJECT_ID(@P1) AND t.is_disabled = 0 GROUP BY t.name, t.object_id ORDER BY t.name",
            name,
        )
        .await?;
    Ok(rows
        .iter()
        .map(|row| TriggerShape {
            commits: text(row.get(5)).map(|body| mentions_commit(&body)),
            ..trigger(row)
        })
        .collect())
}

/// The triggers of a table a foreign key acts on, where one could end the
/// transaction. Only SQL Server lets it.
pub(super) async fn triggers_behind(
    session: &mut dyn ChangeSession,
    cascade: &Cascade,
) -> ChangeResult<Vec<TriggerShape>> {
    if session.database_type().connection_kind() != ConnectionKind::Tds {
        return Ok(Vec::new());
    }
    let mut triggers =
        tds_triggers(session, &[SqlParam::String(cascade.child_sql.clone())]).await?;
    for trigger in &mut triggers {
        trigger.name = format!("{}.{}", cascade.child.1, trigger.name);
    }
    Ok(triggers)
}

/// Text in any other encoding would not come back byte for byte.
fn check_encoding(encoding: &str, wanted: &str) -> ChangeResult<()> {
    if encoding.eq_ignore_ascii_case(wanted) {
        return Ok(());
    }
    Err(refuse(
        "services.data_change.errors.encoding",
        format!(
            "This database stores text as {encoding}. SQLLY could not promise to put that back exactly"
        ),
    )
    .with_arg("encoding", encoding))
}

/// Comments and strings count: a trigger can run text with EXEC.
fn mentions_commit(body: &str) -> bool {
    body.split(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '@' | '#' | '$')))
        .any(|word| word.eq_ignore_ascii_case("COMMIT"))
}

fn names(rows: Vec<Vec<CellValue>>) -> Vec<String> {
    rows.iter().map(|r| string(r, 0)).collect()
}

fn trigger(row: &[CellValue]) -> TriggerShape {
    TriggerShape {
        name: string(row, 0),
        on_insert: flag(row, 1),
        on_update: flag(row, 2),
        on_delete: flag(row, 3),
        instead: flag(row, 4),
        commits: Some(false),
    }
}

fn push_triggers(shape: &mut TableShape, rows: &[Vec<CellValue>]) {
    shape.triggers = rows
        .iter()
        .map(|row| trigger(row))
        .filter(|t| t.on_insert || t.on_update || t.on_delete)
        .collect();
}

async fn load_pg(session: &mut dyn ChangeSession, shape: &mut TableShape) -> ChangeResult<()> {
    let db = session.database_type();
    // `local` acts like `origin` for all but replication itself.
    let role = session
        .query(
            "SELECT setting::text FROM pg_catalog.pg_settings WHERE name = 'session_replication_role'",
            &[],
        )
        .await?;
    shape.replica_role = role.first().is_some_and(|row| string(row, 0) == "replica");
    let name = vec![SqlParam::String(shape_table_sql(db, shape))];
    let nature = session
        .query(
            &format!(
                "{PG_PARTS} SELECT CASE WHEN c.relkind = 'r' AND EXISTS (SELECT 1 FROM pg_catalog.pg_inherits i \
                 WHERE i.inhparent = c.oid) THEN 1::int8 ELSE 0::int8 END, \
                 CASE WHEN EXISTS (SELECT 1 FROM parts JOIN pg_catalog.pg_class f ON f.oid = parts.oid \
                 WHERE f.relkind = 'f') THEN 1::int8 ELSE 0::int8 END, \
                 current_setting('server_encoding')::text \
                 FROM pg_catalog.pg_class c WHERE c.oid = to_regclass($1::text)"
            ),
            &name,
        )
        .await?;
    let nature = nature.first().cloned().unwrap_or_default();
    if flag(&nature, 0) {
        // Rows of a child table show up here without the columns only the
        // child has, and an undo would put them into the wrong table.
        return Err(refuse(
            "services.data_change.errors.inherited",
            format!(
                "Other tables inherit from {}, and their rows would be changed too. Name the table that holds the rows",
                shape.table
            ),
        )
        .with_arg("table", shape.table.clone()));
    }
    if flag(&nature, 1) {
        // Another server commits a foreign partition on its own.
        return Err(super::statement::unsupported("FOREIGN TABLE"));
    }
    if string(&nature, 2).eq_ignore_ascii_case("SQL_ASCII") {
        return check_encoding("SQL_ASCII", "UTF8");
    }
    let columns = session
        .query(
            "SELECT a.attname::text, \
             CASE WHEN t.typtype = 'd' THEN b.typname ELSE t.typname END::text, \
             pg_catalog.format_type(a.atttypid, a.atttypmod)::text, \
             CASE WHEN a.attidentity <> '' THEN 1::int8 ELSE 0::int8 END, \
             CASE WHEN a.attgenerated <> '' THEN 1::int8 ELSE 0::int8 END \
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_catalog.pg_type b ON b.oid = t.typbasetype \
             WHERE a.attrelid = to_regclass($1::text) AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
            &name,
        )
        .await?;
    for row in &columns {
        shape.columns.push(ColumnShape {
            name: string(row, 0),
            class: classify(db, &string(row, 1)),
            type_sql: string(row, 2),
            identity: flag(row, 3),
            computed: flag(row, 4),
            charset: None,
        });
    }
    shape.key = names(
        session
            .query(
                "SELECT a.attname::text FROM pg_catalog.pg_constraint c \
                 CROSS JOIN LATERAL unnest(c.conkey) WITH ORDINALITY AS k(attnum, ord) \
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = c.conrelid AND a.attnum = k.attnum \
                 WHERE c.conrelid = to_regclass($1::text) AND c.contype = 'p' ORDER BY k.ord",
                &name,
            )
            .await?,
    );
    // tgtype bits: 4 insert, 8 delete, 16 update, 64 instead of.
    let triggers = session
        .query(
            &format!("{PG_PARTS} SELECT t.tgname::text, MAX(CASE WHEN (t.tgtype::int4 & 4) <> 0 THEN 1::int8 ELSE 0::int8 END), \
             MAX(CASE WHEN (t.tgtype::int4 & 16) <> 0 THEN 1::int8 ELSE 0::int8 END), \
             MAX(CASE WHEN (t.tgtype::int4 & 8) <> 0 THEN 1::int8 ELSE 0::int8 END), \
             MAX(CASE WHEN (t.tgtype::int4 & 64) <> 0 THEN 1::int8 ELSE 0::int8 END) \
             FROM pg_catalog.pg_trigger t JOIN parts ON parts.oid = t.tgrelid \
             WHERE (NOT t.tgisinternal OR t.tgconstraint = 0) AND t.tgenabled <> 'D' \
             GROUP BY t.tgname ORDER BY t.tgname"),
            &name,
        )
        .await?;
    push_triggers(shape, &triggers);
    // PostgreSQL shows every login all foreign keys. CockroachDB leaves out
    // those of tables the login has no right to.
    if db == DatabaseType::CockroachDb {
        let admin = session
            .query(
                "SELECT CASE WHEN pg_has_role(current_user, 'admin', 'MEMBER') THEN 1::int8 ELSE 0::int8 END",
                &[],
            )
            .await?;
        if !admin.first().is_some_and(|row| flag(row, 0)) {
            let columns = shape.columns.iter().map(|c| c.name.clone());
            shape.hidden_foreign_keys = Some(columns.collect());
        }
    }
    Ok(())
}

/// The connected account the way `information_schema` spells it.
const MYSQL_GRANTEE: &str = "CONCAT('\\'', SUBSTRING(CURRENT_USER(), 1, \
     CHAR_LENGTH(CURRENT_USER()) - CHAR_LENGTH(SUBSTRING_INDEX(CURRENT_USER(), '@', -1)) - 1), \
     '\\'@\\'', SUBSTRING_INDEX(CURRENT_USER(), '@', -1), '\\'')";

/// How the server reads the database in a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GrantNames {
    /// Whether `Shop` and `shop` are two databases.
    keeps_case: bool,
    /// Whether `%` and `_` stand for themselves. `None` if that is unknown.
    literal: Option<bool>,
    /// With an active role, MySQL looks for the name as it is written.
    role: bool,
}

/// Rows of `database pattern, whether it fits, whether it fits in this case,
/// whether it has TRIGGER`; the pattern is empty for a right to the whole
/// server or to the table. Of several patterns that fit a database, MySQL uses
/// only one, and not always the plain name, so all must have it.
fn may_see_triggers(grants: &[Vec<CellValue>], database: &str, names: GrantNames) -> bool {
    let (rest, databases): (Vec<_>, Vec<_>) =
        grants.iter().partition(|row| string(row, 0).is_empty());
    let all_have_it = |fits: &dyn Fn(&[CellValue]) -> bool| {
        let mut fitting = databases.iter().filter(|row| fits(row)).peekable();
        fitting.peek().is_some() && fitting.all(|row| flag(row, 3))
    };
    let as_pattern = |row: &[CellValue]| flag(row, if names.keeps_case { 2 } else { 1 });
    let as_name = |row: &[CellValue]| {
        let mut name = string(row, 0);
        if !names.role {
            name = name.replace("\\_", "_").replace("\\%", "%");
        }
        name == database || !names.keeps_case && name.to_lowercase() == database.to_lowercase()
    };
    rest.iter().any(|row| flag(row, 3))
        || (names.literal == Some(true) || all_have_it(&as_pattern))
            && (names.literal == Some(false) && !names.role || all_have_it(&as_name))
}

async fn load_mysql(session: &mut dyn ChangeSession, shape: &mut TableShape) -> ChangeResult<()> {
    let db = session.database_type();
    let name = vec![
        SqlParam::String(shape.schema.clone()),
        SqlParam::String(shape.table.clone()),
    ];
    let columns = session
        .query(
            "SELECT COLUMN_NAME, DATA_TYPE, COLUMN_TYPE, \
             CASE WHEN EXTRA LIKE '%auto_increment%' THEN 1 ELSE 0 END, \
             CASE WHEN EXTRA LIKE '%VIRTUAL%' OR EXTRA LIKE '%STORED%' OR EXTRA LIKE '%PERSISTENT%' \
             THEN 1 ELSE 0 END, \
             CASE WHEN EXTRA LIKE '%on update%' THEN 1 ELSE 0 END, CHARACTER_SET_NAME \
             FROM information_schema.COLUMNS WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? \
             ORDER BY ORDINAL_POSITION",
            &name,
        )
        .await?;
    for row in &columns {
        if flag(row, 5) {
            shape.auto_updated.push(string(row, 0));
        }
        shape.columns.push(ColumnShape {
            name: string(row, 0),
            class: classify(db, &string(row, 1).to_ascii_lowercase()),
            type_sql: string(row, 2),
            identity: flag(row, 3),
            computed: flag(row, 4),
            charset: text(row.get(6)),
        });
    }
    shape.key = names(
        session
            .query(
                "SELECT COLUMN_NAME FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND INDEX_NAME = 'PRIMARY' ORDER BY SEQ_IN_INDEX",
                &name,
            )
            .await?,
    );
    let triggers = session
        .query(
            "SELECT TRIGGER_NAME, CASE WHEN EVENT_MANIPULATION = 'INSERT' THEN 1 ELSE 0 END, \
             CASE WHEN EVENT_MANIPULATION = 'UPDATE' THEN 1 ELSE 0 END, \
             CASE WHEN EVENT_MANIPULATION = 'DELETE' THEN 1 ELSE 0 END, 0 \
             FROM information_schema.TRIGGERS \
             WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? ORDER BY TRIGGER_NAME",
            &name,
        )
        .await?;
    push_triggers(shape, &triggers);
    // Triggers are left out without a word when this right is missing. Only
    // the latest versions of MariaDB list them all the same.
    // One that comes through a role is not found, which only warns too often.
    let allowed = session
        .query(
            &format!("SELECT '', 1, 1, MAX(PRIVILEGE_TYPE = 'TRIGGER') FROM information_schema.USER_PRIVILEGES \
             WHERE GRANTEE = {MYSQL_GRANTEE} \
             UNION ALL SELECT TABLE_SCHEMA, MAX(? LIKE TABLE_SCHEMA), MAX(CAST(? AS BINARY) LIKE CAST(TABLE_SCHEMA AS BINARY)), MAX(PRIVILEGE_TYPE = 'TRIGGER') \
             FROM information_schema.SCHEMA_PRIVILEGES WHERE GRANTEE = {MYSQL_GRANTEE} GROUP BY TABLE_SCHEMA \
             UNION ALL SELECT '', 1, 1, MAX(PRIVILEGE_TYPE = 'TRIGGER') FROM information_schema.TABLE_PRIVILEGES \
             WHERE GRANTEE = {MYSQL_GRANTEE} AND TABLE_SCHEMA = ? AND TABLE_NAME = ?"),
            &[name[0].clone(), name[0].clone(), name[0].clone(), name[1].clone()],
        )
        .await;
    let case = session.query("SELECT @@lower_case_table_names", &[]).await;
    // Fails where there are no roles.
    let role = session.query("SELECT CURRENT_ROLE()", &[]).await;
    let first = |rows: StudioResult<Vec<Vec<CellValue>>>| {
        rows.ok().and_then(|rows| text(rows.first()?.first()))
    };
    let grant_names = GrantNames {
        keeps_case: first(case).is_none_or(|n| n == "0"),
        literal: server_hidden::partial_revokes(session).await,
        role: first(role).is_some_and(|role| !role.is_empty() && role != "NONE"),
    };
    let revokes = server_hidden::mysql_revokes(session).await;
    let revoked = |test: &dyn Fn(&server_hidden::Revoke) -> bool| {
        revokes.as_ref().is_none_or(|all| all.iter().any(test))
    };
    shape.hidden_triggers = revoked(&|r| r.hides_triggers_of(&shape.schema))
        || !allowed.is_ok_and(|rows| may_see_triggers(&rows, &shape.schema, grant_names));
    // Foreign keys are listed only for tables this login has rights on, and by
    // MariaDB in full only for one that may do more than read them.
    let sees_all = session
        .query(
            &format!(
                "SELECT CASE WHEN SUM(PRIVILEGE_TYPE = 'SELECT') > 0 AND (VERSION() NOT LIKE '%MariaDB%' \
                 OR SUM(PRIVILEGE_TYPE IN ('INSERT', 'UPDATE', 'DELETE', 'REFERENCES')) > 0) THEN 1 ELSE 0 END \
                 FROM information_schema.USER_PRIVILEGES WHERE GRANTEE = {MYSQL_GRANTEE}"
            ),
            &[],
        )
        .await;
    if revoked(&server_hidden::Revoke::hides_foreign_keys)
        || !sees_all.is_ok_and(|rows| rows.first().is_some_and(|r| flag(r, 0)))
    {
        let columns = session
            .query(
                "SELECT DISTINCT COLUMN_NAME FROM information_schema.STATISTICS \
                 WHERE TABLE_SCHEMA = ? AND TABLE_NAME = ? AND COLUMN_NAME IS NOT NULL ORDER BY COLUMN_NAME",
                &name,
            )
            .await?;
        shape.hidden_foreign_keys = Some(names(columns));
    }
    Ok(())
}

async fn load_sqlite(session: &mut dyn ChangeSession, shape: &mut TableShape) -> ChangeResult<()> {
    let db = session.database_type();
    let encoding = session.query("PRAGMA encoding", &[]).await?;
    check_encoding(
        &encoding.first().map(|r| string(r, 0)).unwrap_or_default(),
        "UTF-8",
    )?;
    let name = vec![SqlParam::String(shape.table.clone())];
    let ddl = session
        .query(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND lower(name) = lower(?1)",
            &name,
        )
        .await?;
    let ddl = ddl.first().map(|row| string(row, 0)).unwrap_or_default();
    let words: Vec<String> = sqlly_lang::tokenizer::tokenize(&ddl)
        .iter()
        .filter(|t| {
            !matches!(
                t.kind,
                sqlly_lang::tokenizer::TokenKind::Whitespace
                    | sqlly_lang::tokenizer::TokenKind::Comment
            )
        })
        .map(|t| t.text.to_ascii_uppercase())
        .collect();
    if words.windows(2).any(|w| w == ["CONFLICT", "REPLACE"]) {
        // A colliding value would silently delete a row nobody reviewed.
        return Err(super::statement::unsupported("ON CONFLICT REPLACE"));
    }
    // hidden: 0 ordinary, 2 and 3 generated.
    let columns = session
        .query(
            "SELECT name, type, pk, hidden FROM pragma_table_xinfo(?1) WHERE hidden <> 1 ORDER BY cid",
            &name,
        )
        .await?;
    let mut key: Vec<(u64, String)> = Vec::new();
    for row in &columns {
        let position = number(row.get(2)).unwrap_or(0);
        if position > 0 {
            key.push((position, string(row, 0)));
        }
        shape.columns.push(ColumnShape {
            name: string(row, 0),
            class: classify(db, ""),
            type_sql: string(row, 1),
            identity: false,
            computed: string(row, 3) != "0",
            charset: None,
        });
    }
    key.sort();
    shape.key = key.into_iter().map(|(_, name)| name).collect();
    let triggers = session
        .query(
            "SELECT name, sql FROM sqlite_schema WHERE type = 'trigger' AND lower(tbl_name) = lower(?1) ORDER BY name",
            &name,
        )
        .await?;
    for row in &triggers {
        // The event stands before ON; a trigger body can mention any verb.
        let sql = string(row, 1).to_ascii_uppercase();
        let head = sql.split(" ON ").next().unwrap_or(&sql);
        shape.triggers.push(TriggerShape {
            name: string(row, 0),
            on_insert: head.contains("INSERT")
                || !head.contains("DELETE") && !head.contains("UPDATE"),
            on_update: head.contains("UPDATE")
                || !head.contains("DELETE") && !head.contains("INSERT"),
            on_delete: head.contains("DELETE")
                || !head.contains("UPDATE") && !head.contains("INSERT"),
            instead: false,
            commits: Some(false),
        });
    }
    Ok(())
}

/// DuckDB has no triggers and no cascading foreign keys.
async fn load_duckdb(session: &mut dyn ChangeSession, shape: &mut TableShape) -> ChangeResult<()> {
    let db = session.database_type();
    let name = vec![
        SqlParam::String(shape.schema.clone()),
        SqlParam::String(shape.table.clone()),
    ];
    let columns = session
        .query(
            "SELECT c.column_name, c.data_type, CASE WHEN g.is_generated = 'ALWAYS' THEN 1 ELSE 0 END \
             FROM duckdb_columns() c LEFT JOIN information_schema.columns g \
             ON g.table_catalog = c.database_name AND g.table_schema = c.schema_name \
             AND g.table_name = c.table_name AND g.column_name = c.column_name \
             WHERE c.database_name = current_database() AND c.schema_name = ? AND c.table_name = ? \
             ORDER BY c.column_index",
            &name,
        )
        .await?;
    for row in &columns {
        let type_sql = string(row, 1);
        let lower = type_sql.to_ascii_lowercase();
        // Arrays, lists, structs and maps have no exact text form.
        let base = if lower.ends_with(']') {
            "nested"
        } else if lower.starts_with("timestamp with time zone") {
            "timestamp with time zone"
        } else {
            lower.split('(').next().unwrap_or(&lower)
        };
        shape.columns.push(ColumnShape {
            name: string(row, 0),
            class: classify(db, base),
            type_sql,
            identity: false,
            computed: flag(row, 2),
            charset: None,
        });
    }
    shape.key = names(
        session
            .query(
                "SELECT unnest(constraint_column_names) FROM duckdb_constraints() \
                 WHERE database_name = current_database() AND schema_name = ? AND table_name = ? \
                 AND constraint_type = 'PRIMARY KEY'",
                &name,
            )
            .await?,
    );
    Ok(())
}

/// The connected database's own name and, where the engine has one, an
/// identity no other server shares.
pub(super) async fn identity(
    session: &mut dyn ChangeSession,
) -> ChangeResult<(String, Option<String>)> {
    let db = session.database_type();
    // What can be read varies with the version and with the login's rights.
    // The most telling answer comes first, and the first that works counts.
    let candidates: &[&str] = match db.connection_kind() {
        ConnectionKind::Tds => &[
            "SELECT DB_NAME(), CONCAT(@@SERVERNAME, '/', (SELECT service_broker_guid FROM sys.databases WHERE database_id = DB_ID()))",
            "SELECT DB_NAME(), NULL",
        ],
        ConnectionKind::PostgresWire => &[
            "SELECT current_database()::text, concat_ws('/', \
             (SELECT system_identifier FROM pg_catalog.pg_control_system())::text, \
             (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database())::text, \
             coalesce(host(inet_server_addr()), 'local'), coalesce(inet_server_port(), 0)::text)",
            "SELECT current_database()::text, concat_ws('/', 'address', \
             (SELECT oid FROM pg_catalog.pg_database WHERE datname = current_database())::text, \
             coalesce(host(inet_server_addr()), 'local'), coalesce(inet_server_port(), 0)::text)",
            "SELECT current_database()::text, NULL::text",
        ],
        ConnectionKind::MySqlWire => &[
            "SELECT DATABASE(), CONCAT_WS('/', @@server_uuid, @@hostname, @@port)",
            // MariaDB has no server_uuid.
            "SELECT DATABASE(), CONCAT_WS('/', @@hostname, @@port, @@server_id)",
            "SELECT DATABASE(), NULL",
        ],
        ConnectionKind::SqliteFile => &["SELECT 'main', NULL"],
        _ => &["SELECT current_database(), NULL"],
    };
    let mut answer = session.query(candidates[0], &[]).await;
    for sql in &candidates[1..] {
        if answer.is_ok() {
            break;
        }
        answer = session.query(sql, &[]).await;
    }
    let rows = answer?;
    let row = rows.first().cloned().unwrap_or_default();
    Ok((
        string(&row, 0),
        text(row.get(1)).filter(|id| !id.trim_matches('/').is_empty()),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_grant_without_the_trigger_right_leaves_it_open() {
        let row = |pattern: &str, fits: [i64; 2], trigger: i64| {
            let mut row = vec![CellValue::String(pattern.into())];
            row.extend([fits[0], fits[1], trigger].map(CellValue::I64));
            row
        };
        let grant = |pattern: &str, fits: i64, trigger: i64| row(pattern, [fits; 2], trigger);
        let mut nothing = grant("", 1, 0);
        nothing[3] = CellValue::Null;
        let plain = GrantNames {
            keeps_case: true,
            literal: Some(false),
            role: false,
        };
        for (grants, sees) in [
            (vec![], false),
            (vec![nothing.clone(), nothing.clone()], false),
            (vec![grant("", 1, 1), grant("shop", 1, 0)], true),
            (vec![nothing.clone(), grant("shop", 1, 1)], true),
            (vec![grant("sh%", 1, 1), grant("shop", 1, 0)], false),
            (vec![grant("sh%", 1, 0), grant("shop", 1, 1)], false),
            (vec![grant("shop", 1, 1), grant("other", 0, 0)], true),
            (vec![grant("other", 0, 1)], false),
        ] {
            assert_eq!(may_see_triggers(&grants, "shop", plain), sees, "{grants:?}");
        }
        // Whether the wildcards count, whether that is known, and with a role.
        let literal = GrantNames {
            literal: Some(true),
            ..plain
        };
        let unknown = GrantNames {
            literal: None,
            ..plain
        };
        let role = GrantNames {
            role: true,
            ..plain
        };
        for (pattern, sees) in [
            ("my\\_shop", [true, true, true, false]),
            ("my_shop", [true, true, true, true]),
            ("my%", [true, false, false, false]),
        ] {
            let grants = [grant(pattern, 1, 1)];
            let found = [plain, literal, unknown, role]
                .map(|names| may_see_triggers(&grants, "my_shop", names));
            assert_eq!(found, sees, "{pattern}");
        }
        // `Shop` is another database where the server keeps case.
        let folds = GrantNames {
            keeps_case: false,
            ..literal
        };
        let grants = [row("Shop", [1, 0], 1)];
        for (names, sees) in [(plain, false), (literal, false), (folds, true)] {
            assert_eq!(may_see_triggers(&grants, "shop", names), sees, "{names:?}");
        }
    }
}
