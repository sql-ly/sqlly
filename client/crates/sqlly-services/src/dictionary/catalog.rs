//! What a dictionary describes: tables, views, columns, keys, routines and
//! the descriptions the database holds.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sqlly_core::{ConnectionProfile, ObjectKind, StudioError};
use sqlly_intel::metadata::ddl::render_sql_type;
use sqlly_lang::sqlmodel::{ConnectionKind, DatabaseType};
use tokio_util::sync::CancellationToken;

use super::DictionaryError;
use crate::Services;
use crate::alter::supports_comments;
use crate::dump_catalog::{engine_owned_labels, engine_owned_objects_sql, is_engine_schema};
use crate::dump_render::table_key;
use crate::metadata::{ForeignKeyRow, MetadataNode, load_object_comments};
use crate::tool_read::{ReadError, ToolTable, read_table};

/// Rows of one catalog read. A catalog past it is refused, never cut.
const CATALOG_ROWS: usize = 500_000;

/// A table, view or routine. The schema is empty where the engine has none
/// or where it only repeats the database's name.
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ObjectId {
    #[serde(default)]
    pub schema: String,
    pub name: String,
}

impl ObjectId {
    pub fn new(schema: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            schema: schema.into(),
            name: name.into(),
        }
    }

    pub fn label(&self) -> String {
        table_key(&self.schema, &self.name)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableKind {
    Table,
    View,
    MaterializedView,
    /// PostgreSQL: a table whose rows live on another server.
    ForeignTable,
}

impl TableKind {
    pub fn english(self) -> &'static str {
        match self {
            Self::Table => "Table",
            Self::View => "View",
            Self::MaterializedView => "Materialized view",
            Self::ForeignTable => "Foreign table",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Column {
    pub name: String,
    pub type_name: String,
    pub nullable: Option<bool>,
    pub identity: bool,
    pub generated: bool,
    pub default: Option<String>,
    /// Position in the primary key, from 1.
    pub key: Option<i64>,
    pub comment: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    pub id: ObjectId,
    pub kind: TableKind,
    pub columns: Vec<Column>,
    pub comment: String,
}

impl Table {
    pub fn column(&self, name: &str) -> Option<&Column> {
        self.columns
            .iter()
            .find(|c| c.name == name)
            .or_else(|| self.columns.iter().find(|c| same(&c.name, name)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Routine {
    pub id: ObjectId,
    pub kind: &'static str,
}

/// One foreign key. Its name is left out: engines invent names that differ
/// between two copies of the same schema.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Relation {
    pub from: ObjectId,
    pub from_columns: Vec<String>,
    pub to: ObjectId,
    pub to_columns: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct Catalog {
    pub engine: DatabaseType,
    pub tables: Vec<Table>,
    pub routines: Vec<Routine>,
    pub relations: Vec<Relation>,
    /// The engine stores descriptions, so files and database are merged.
    pub keeps_comments: bool,
}

impl Catalog {
    pub fn table(&self, id: &ObjectId) -> Option<&Table> {
        self.tables
            .binary_search_by(|t| t.id.cmp(id))
            .ok()
            .map(|at| &self.tables[at])
    }

    /// The foreign keys of one table. [`Self::relations`] is sorted by it.
    pub fn outgoing(&self, id: &ObjectId) -> &[Relation] {
        let start = self.relations.partition_point(|r| r.from < *id);
        let rest = &self.relations[start..];
        &rest[..rest.partition_point(|r| r.from == *id)]
    }

    /// Whether the column read of this engine has defaults at all.
    pub fn reads_defaults(&self) -> bool {
        columns_sql(self.engine).is_some_and(|sql| sql.contains(" AS column_default"))
    }

    /// The relation's key columns are also the whole primary key, so a row
    /// has at most one row on the other side.
    pub fn one_to_one(&self, relation: &Relation) -> bool {
        self.table(&relation.from).is_some_and(|table| {
            let key: BTreeSet<&str> = table
                .columns
                .iter()
                .filter(|c| c.key.is_some())
                .map(|c| c.name.as_str())
                .collect();
            let from: BTreeSet<&str> = relation.from_columns.iter().map(String::as_str).collect();
            !key.is_empty() && key == from
        })
    }

    /// A row may have no row on the other side.
    pub fn optional(&self, relation: &Relation) -> bool {
        self.table(&relation.from).is_none_or(|table| {
            relation.from_columns.iter().any(|name| {
                table
                    .column(name)
                    .is_none_or(|c| c.nullable.unwrap_or(true))
            })
        })
    }

    /// Find `schema.name`, `name`, or `schema.name.column` / `name.column`,
    /// with or without quotes.
    pub fn find(&self, text: &str) -> Result<(ObjectId, Option<String>), DictionaryError> {
        let parts = split_name(text);
        let unknown = || DictionaryError::UnknownTarget(text.trim().to_string());
        if parts.is_empty() {
            return Err(unknown());
        }
        // Everything is the table first, then the last part is a column.
        if let Some(id) = self.find_table(&parts)? {
            return Ok((id, None));
        }
        let (column, table) = parts.split_last().ok_or_else(unknown)?;
        let Some(id) = self.find_table(table)? else {
            return Err(unknown());
        };
        let column = self
            .table(&id)
            .and_then(|t| t.column(column))
            .ok_or_else(unknown)?;
        let name = column.name.clone();
        Ok((id, Some(name)))
    }

    fn find_table(&self, parts: &[String]) -> Result<Option<ObjectId>, DictionaryError> {
        let (schema, name) = match parts {
            [name] => (None, name),
            [schema, name] => (Some(schema), name),
            [_, schema, name] => (Some(schema), name),
            _ => return Ok(None),
        };
        let matching = |exact: bool| {
            self.tables
                .iter()
                .map(|t| &t.id)
                .filter(|id| {
                    let eq = |a: &str, b: &str| if exact { a == b } else { same(a, b) };
                    eq(&id.name, name) && schema.is_none_or(|s| eq(&id.schema, s))
                })
                .collect::<Vec<_>>()
        };
        let mut found = matching(true);
        if found.is_empty() {
            found = matching(false);
        }
        match found.as_slice() {
            [] => Ok(None),
            [one] => Ok(Some((*one).clone())),
            many => Err(DictionaryError::AmbiguousTarget {
                name: name.clone(),
                schemas: many
                    .iter()
                    .map(|id| id.label())
                    .collect::<Vec<_>>()
                    .join(", "),
            }),
        }
    }
}

/// Names compared the way most engines compare unquoted ones.
pub(super) fn same(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Split a dotted name, honouring `"…"`, `[…]` and backticks.
pub(super) fn split_name(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut part = String::new();
    let mut close: Option<char> = None;
    let mut chars = text.trim().chars().peekable();
    while let Some(ch) = chars.next() {
        match close {
            Some(end) if ch == end => {
                if chars.peek() == Some(&end) {
                    chars.next();
                    part.push(end);
                } else {
                    close = None;
                }
            }
            Some(_) => part.push(ch),
            None => match ch {
                '"' | '`' if part.is_empty() => close = Some(ch),
                '[' if part.is_empty() => close = Some(']'),
                '.' => parts.push(std::mem::take(&mut part)),
                _ => part.push(ch),
            },
        }
    }
    parts.push(part);
    if parts.iter().any(String::is_empty) {
        return Vec::new();
    }
    parts
}

/// Whether the engine merely lacks this kind of object. Anything else is a
/// failed read and stops the build: a file written without keys because the
/// key read failed would look like the keys were dropped.
fn absent(error: &StudioError) -> bool {
    matches!(
        error,
        StudioError::NotImplemented(_)
            | StudioError::CapabilityNotSupported(_)
            | StudioError::CapabilityNotSupportedMessage(_)
    )
}

fn or_absent<T>(result: Result<Vec<T>, StudioError>) -> Result<Vec<T>, DictionaryError> {
    match result {
        Ok(rows) => Ok(rows),
        Err(error) if absent(&error) => Ok(Vec::new()),
        Err(error) => Err(ReadError::Failed(error.to_string()).into()),
    }
}

/// One whole catalog read; a cut one is an error.
pub(super) async fn read_all(
    services: &Services,
    profile: &ConnectionProfile,
    sql: &str,
    what: &'static str,
    cancel: &CancellationToken,
) -> Result<ToolTable, DictionaryError> {
    let table = read_table(services.queries.clone(), profile, sql, CATALOG_ROWS, cancel).await?;
    if table.truncated {
        return Err(DictionaryError::TooLarge(what));
    }
    Ok(table)
}

/// Read the whole catalog of the profile's database.
pub async fn load(
    services: &Services,
    profile: &ConnectionProfile,
    cancel: &CancellationToken,
) -> Result<Catalog, DictionaryError> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ReadError::Cancelled.into()),
        catalog = load_uncancelled(services, profile, cancel) => catalog,
    }
}

async fn load_uncancelled(
    services: &Services,
    profile: &ConnectionProfile,
    cancel: &CancellationToken,
) -> Result<Catalog, DictionaryError> {
    let engine = profile.database_type;
    if engine.is_command_engine() || engine.is_document_store() {
        return Err(DictionaryError::NoTables(engine.display_name()));
    }
    let database = profile.database.clone().unwrap_or_default();
    let metadata = services.metadata.as_ref();
    let names = Names {
        engine,
        database: database.clone(),
    };

    let owned = match engine_owned_objects_sql(engine) {
        Some(sql) => {
            let rows = read_all(services, profile, sql, "system objects", cancel).await?;
            engine_owned_labels(&rows.rows)
        }
        None => BTreeSet::new(),
    };
    let mut tables: BTreeMap<ObjectId, Table> = BTreeMap::new();
    match columns_sql(engine) {
        Some(sql) => {
            let rows = read_all(services, profile, &sql, "columns", cancel).await?;
            if let Some(name) = hidden_default(&rows) {
                return Err(ReadError::Failed(format!(
                    "this login may not see the default or the expression of {name}; grant it VIEW DEFINITION, or the files would lose that text"
                ))
                .into());
            }
            add_columns(&mut tables, &rows, &names, &owned);
        }
        None => {
            let mut add = |nodes: Vec<MetadataNode>, kind: TableKind| {
                for node in nodes {
                    let schema = node.schema.unwrap_or_default();
                    if node.partition_of.is_none() && names.wanted(&schema, &node.name, &owned) {
                        let id = names.id(&schema, &node.name);
                        tables.insert(
                            id.clone(),
                            Table {
                                id,
                                kind,
                                columns: Vec::new(),
                                comment: String::new(),
                            },
                        );
                    }
                }
            };
            add(
                or_absent(metadata.list_tables(profile, &database, None).await)?,
                TableKind::Table,
            );
            add(
                or_absent(metadata.list_views(profile, &database, None).await)?,
                TableKind::View,
            );
            add(
                or_absent(
                    metadata
                        .list_materialized_views(profile, &database, None)
                        .await,
                )?,
                TableKind::MaterializedView,
            );
            for row in or_absent(metadata.list_all_columns(profile, &database).await)? {
                if let Some(table) = tables.get_mut(&names.id(&row.schema, &row.object)) {
                    table.columns.push(Column {
                        name: row.column,
                        type_name: row.type_name.unwrap_or_default(),
                        nullable: row.nullable,
                        identity: row.is_identity,
                        ..Column::default()
                    });
                }
            }
        }
    }

    for row in or_absent(metadata.list_primary_keys(profile, &database).await)? {
        if let Some(table) = tables.get_mut(&names.id(&row.schema, &row.table))
            && let Some(column) = table.columns.iter_mut().find(|c| c.name == row.column)
        {
            column.key = Some(row.key_ordinal);
        }
    }

    let mut keys = if let Some(sql) = sqlite_keys_sql(engine) {
        let rows = read_all(services, profile, sql, "foreign keys", cancel).await?;
        sqlite_keys(&rows)
    } else {
        or_absent(metadata.list_foreign_keys(profile, &database).await)?
    };
    if let Some(sql) = inherited_keys_sql(engine) {
        let rows = read_all(services, profile, sql, "foreign keys", cancel).await?;
        drop_inherited(&mut keys, &rows);
    }
    let mut relations = relations(keys, &names);
    respell(&mut relations, &tables, engine);
    relations.retain(|r| tables.contains_key(&r.from));

    let keeps_comments = supports_comments(engine);
    if keeps_comments {
        let rows =
            or_absent(load_object_comments(metadata, profile, &database, None, None, None).await)?;
        for row in rows {
            let Some(table) = tables.get_mut(&names.id(&row.schema, &row.table)) else {
                continue;
            };
            let slot = match row.column.filter(|c| !c.is_empty()) {
                None => Some(&mut table.comment),
                Some(name) => table
                    .columns
                    .iter_mut()
                    .find(|c| c.name == name)
                    .map(|c| &mut c.comment),
            };
            if let Some(slot) = slot {
                *slot = super::merge::tidy(&row.comment);
            }
        }
    }

    let routines: BTreeSet<Routine> = or_absent(
        metadata
            .list_programmable_objects(profile, &database, None)
            .await,
    )?
    .into_iter()
    .filter_map(|node| {
        let schema = node.schema.clone().unwrap_or_default();
        names.wanted(&schema, &node.name, &owned).then(|| Routine {
            id: names.id(&schema, &node.name),
            kind: routine_kind(node.kind),
        })
    })
    .collect();

    Ok(Catalog {
        engine,
        tables: tables.into_values().collect(),
        routines: routines.into_iter().collect(),
        relations,
        keeps_comments,
    })
}

fn routine_kind(kind: ObjectKind) -> &'static str {
    match kind {
        ObjectKind::StoredProcedure => "Procedure",
        ObjectKind::ScalarFunction | ObjectKind::TableFunction | ObjectKind::AggregateFunction => {
            "Function"
        }
        ObjectKind::Trigger => "Trigger",
        _ => "Routine",
    }
}

/// How this connection's catalog names become [`ObjectId`]s.
pub(super) struct Names {
    pub engine: DatabaseType,
    pub database: String,
}

impl Names {
    /// The schema of these engines is the database itself, or always `main`.
    /// Naming it would make the files differ between two copies.
    fn implied(&self, schema: &str) -> bool {
        match self.engine.connection_kind() {
            ConnectionKind::MySqlWire | ConnectionKind::ClickHouseHttp => {
                self.database.is_empty() || same(schema, &self.database)
            }
            ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => same(schema, "main"),
            _ => false,
        }
    }

    pub(super) fn id(&self, schema: &str, name: &str) -> ObjectId {
        let schema = if self.implied(schema) { "" } else { schema };
        ObjectId::new(schema, name)
    }

    fn wanted(&self, schema: &str, name: &str, owned: &BTreeSet<String>) -> bool {
        (self.implied(schema) || !is_engine_schema(self.engine, schema))
            && !owned.contains(&table_key(schema, name))
    }
}

fn add_columns(
    tables: &mut BTreeMap<ObjectId, Table>,
    rows: &ToolTable,
    names: &Names,
    owned: &BTreeSet<String>,
) {
    for row in 0..rows.rows.len() {
        let schema = rows.text(row, &["schema_name"]).unwrap_or_default();
        let Some(object) = rows.text(row, &["object_name"]) else {
            continue;
        };
        if !names.wanted(&schema, &object, owned) {
            continue;
        }
        let id = names.id(&schema, &object);
        let table = tables.entry(id.clone()).or_insert_with(|| Table {
            id,
            kind: match rows.text(row, &["object_kind"]).as_deref() {
                Some("V") => TableKind::View,
                Some("M") => TableKind::MaterializedView,
                Some("F") => TableKind::ForeignTable,
                _ => TableKind::Table,
            },
            columns: Vec::new(),
            comment: String::new(),
        });
        let Some(name) = rows.text(row, &["column_name"]) else {
            continue;
        };
        let type_name = rows.text(row, &["type_name"]).unwrap_or_default();
        table.columns.push(Column {
            name,
            // Only SQL Server's read has a length; the others spell it out.
            type_name: if rows.column(&["max_length"]).is_some() {
                render_sql_type(
                    &type_name,
                    rows.integer(row, &["max_length"]),
                    rows.integer(row, &["type_precision"]),
                    rows.integer(row, &["type_scale"]),
                )
            } else {
                type_name
            },
            nullable: rows.integer(row, &["is_nullable"]).map(|n| n != 0),
            identity: rows.integer(row, &["is_identity"]) == Some(1),
            generated: rows.integer(row, &["is_generated"]) == Some(1),
            default: rows.text(row, &["column_default"]),
            key: None,
            comment: String::new(),
        });
    }
}

/// Columns of a composite key arrive in key order but keys may interleave,
/// so they are grouped by the key's own name first.
fn relations(rows: Vec<ForeignKeyRow>, names: &Names) -> Vec<Relation> {
    let mut grouped: BTreeMap<(ObjectId, String, ObjectId), Relation> = BTreeMap::new();
    for row in rows {
        let from = names.id(&row.from_schema, &row.from_table);
        let to = names.id(&row.to_schema, &row.to_table);
        let relation = grouped
            .entry((from.clone(), row.constraint_name, to.clone()))
            .or_insert_with(|| Relation {
                from,
                from_columns: Vec::new(),
                to,
                to_columns: Vec::new(),
            });
        relation.from_columns.push(row.from_column);
        relation.to_columns.push(row.to_column);
    }
    let mut all: Vec<Relation> = grouped.into_values().collect();
    all.sort();
    all.dedup();
    all
}

/// SQLite and MySQL may keep a key's names in the case somebody typed, which
/// is not always the case of the table.
fn respell(
    relations: &mut Vec<Relation>,
    tables: &BTreeMap<ObjectId, Table>,
    engine: DatabaseType,
) {
    if !matches!(
        engine.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp | ConnectionKind::MySqlWire
    ) {
        return;
    }
    let fix = |id: &mut ObjectId, columns: &mut Vec<String>| {
        if !tables.contains_key(id) {
            let mut alike = tables
                .keys()
                .filter(|t| same(&t.schema, &id.schema) && same(&t.name, &id.name));
            if let (Some(only), None) = (alike.next(), alike.next()) {
                *id = only.clone();
            }
        }
        if let Some(table) = tables.get(id) {
            for name in columns {
                if let Some(column) = table.column(name) {
                    *name = column.name.clone();
                }
            }
        }
    };
    for r in relations.iter_mut() {
        fix(&mut r.from, &mut r.from_columns);
        fix(&mut r.to, &mut r.to_columns);
    }
    relations.sort();
    relations.dedup();
}

/// A foreign key to a partitioned table has a copy for every partition.
fn inherited_keys_sql(engine: DatabaseType) -> Option<&'static str> {
    matches!(engine.connection_kind(), ConnectionKind::PostgresWire).then_some(
        "SELECT n.nspname AS schema_name, c.relname AS object_name, k.conname AS constraint_name FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE k.contype = 'f' AND COALESCE(to_jsonb(k) ->> 'conparentid', '0') <> '0'",
    )
}

fn drop_inherited(keys: &mut Vec<ForeignKeyRow>, inherited: &ToolTable) {
    let inherited: BTreeSet<(String, String, String)> = (0..inherited.rows.len())
        .filter_map(|row| {
            Some((
                inherited.text(row, &["schema_name"])?,
                inherited.text(row, &["object_name"])?,
                inherited.text(row, &["constraint_name"])?,
            ))
        })
        .collect();
    keys.retain(|k| {
        !inherited.contains(&(
            k.from_schema.clone(),
            k.from_table.clone(),
            k.constraint_name.clone(),
        ))
    });
}

/// SQL Server gives NULL for the text of a default the login may not see.
fn hidden_default(rows: &ToolTable) -> Option<String> {
    let row = (0..rows.rows.len()).find(|row| rows.integer(*row, &["is_hidden"]) == Some(1))?;
    let part = |name: &str| rows.text(row, &[name]).unwrap_or_default();
    Some(format!(
        "{}.{}.{}",
        part("schema_name"),
        part("object_name"),
        part("column_name")
    ))
}

/// SQLite leaves the target column out when a key names only the table; the
/// shared read drops such keys, so this one asks the table for its key.
fn sqlite_keys_sql(engine: DatabaseType) -> Option<&'static str> {
    matches!(
        engine.connection_kind(),
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp
    )
    .then_some(
        "SELECT m.name AS from_table, f.id AS key_id, f.\"from\" AS from_column, f.\"table\" AS to_table, COALESCE(f.\"to\", (SELECT c.name FROM pragma_table_info(f.\"table\") c WHERE c.pk = f.seq + 1), '') AS to_column FROM sqlite_master m JOIN pragma_foreign_key_list(m.name) f WHERE m.type = 'table' AND substr(m.name, 1, 7) <> 'sqlite_' ORDER BY m.name, f.id, f.seq",
    )
}

fn sqlite_keys(rows: &ToolTable) -> Vec<ForeignKeyRow> {
    (0..rows.rows.len())
        .filter_map(|row| {
            Some(ForeignKeyRow {
                constraint_name: rows.text(row, &["key_id"])?,
                from_schema: "main".to_string(),
                from_table: rows.text(row, &["from_table"])?,
                from_column: rows.text(row, &["from_column"])?,
                to_schema: "main".to_string(),
                to_table: rows.text(row, &["to_table"])?,
                to_column: rows.text(row, &["to_column"]).unwrap_or_default(),
            })
        })
        .collect()
}

/// Every column of every table and view in one read, with full types and
/// defaults. `None` falls back to the shared listing, which has neither.
fn columns_sql(engine: DatabaseType) -> Option<String> {
    let sql = match engine.connection_kind() {
        ConnectionKind::Tds => {
            "SELECT s.name AS schema_name, o.name AS object_name, CASE o.type WHEN 'V' THEN 'V' ELSE 'T' END AS object_kind, c.name AS column_name, ty.name AS type_name, c.max_length AS max_length, c.precision AS type_precision, c.scale AS type_scale, CAST(c.is_nullable AS int) AS is_nullable, CAST(c.is_identity AS int) AS is_identity, CAST(c.is_computed AS int) AS is_generated, COALESCE(cc.definition, dc.definition) AS column_default, CASE WHEN (c.is_computed = 1 AND cc.definition IS NULL) OR (dc.object_id IS NOT NULL AND dc.definition IS NULL) THEN 1 ELSE 0 END AS is_hidden FROM sys.columns c JOIN sys.objects o ON o.object_id = c.object_id JOIN sys.schemas s ON s.schema_id = o.schema_id JOIN sys.types ty ON ty.user_type_id = c.user_type_id LEFT JOIN sys.computed_columns cc ON cc.object_id = c.object_id AND cc.column_id = c.column_id LEFT JOIN sys.default_constraints dc ON dc.parent_object_id = c.object_id AND dc.parent_column_id = c.column_id WHERE o.type IN ('U', 'V') AND o.is_ms_shipped = 0 ORDER BY s.name, o.name, c.column_id"
        }
        // Columns newer than the oldest supported server are read through
        // jsonb, where a missing one is NULL instead of an error.
        ConnectionKind::PostgresWire => {
            "SELECT n.nspname AS schema_name, c.relname AS object_name, CASE c.relkind WHEN 'v' THEN 'V' WHEN 'm' THEN 'M' WHEN 'f' THEN 'F' ELSE 'T' END AS object_kind, a.attname AS column_name, pg_catalog.format_type(a.atttypid, a.atttypmod) AS type_name, (NOT a.attnotnull)::int AS is_nullable, (COALESCE(to_jsonb(a) ->> 'attidentity', '') <> '')::int AS is_identity, (COALESCE(to_jsonb(a) ->> 'attgenerated', '') <> '')::int AS is_generated, pg_catalog.pg_get_expr(d.adbin, d.adrelid) AS column_default FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace LEFT JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND n.nspname <> 'information_schema' AND left(n.nspname, 3) <> 'pg_' AND COALESCE(to_jsonb(c) ->> 'relispartition', 'false') <> 'true' ORDER BY n.nspname, c.relname, a.attnum"
        }
        ConnectionKind::MySqlWire => {
            "SELECT c.table_schema AS schema_name, c.table_name AS object_name, CASE t.table_type WHEN 'VIEW' THEN 'V' ELSE 'T' END AS object_kind, c.column_name AS column_name, c.column_type AS type_name, IF(c.is_nullable = 'YES', 1, 0) AS is_nullable, IF(c.extra LIKE '%auto_increment%', 1, 0) AS is_identity, IF(COALESCE(c.generation_expression, '') <> '', 1, 0) AS is_generated, COALESCE(NULLIF(c.generation_expression, ''), c.column_default) AS column_default FROM information_schema.columns c JOIN information_schema.tables t ON t.table_schema = c.table_schema AND t.table_name = c.table_name WHERE c.table_schema = DATABASE() ORDER BY c.table_name, c.ordinal_position"
        }
        ConnectionKind::SqliteFile | ConnectionKind::HranaHttp => {
            "SELECT 'main' AS schema_name, m.name AS object_name, CASE m.type WHEN 'view' THEN 'V' ELSE 'T' END AS object_kind, c.name AS column_name, c.type AS type_name, CASE WHEN c.\"notnull\" <> 0 OR (c.pk > 0 AND UPPER(c.type) = 'INTEGER') THEN 0 ELSE 1 END AS is_nullable, 0 AS is_identity, CASE WHEN c.hidden IN (2, 3) THEN 1 ELSE 0 END AS is_generated, c.dflt_value AS column_default FROM sqlite_master m JOIN pragma_table_xinfo(m.name) c WHERE m.type IN ('table', 'view') AND substr(m.name, 1, 7) <> 'sqlite_' AND c.hidden <> 1 ORDER BY m.name, c.cid"
        }
        ConnectionKind::DuckDbFile => {
            "SELECT c.schema_name AS schema_name, c.table_name AS object_name, CASE WHEN v.view_name IS NULL THEN 'T' ELSE 'V' END AS object_kind, c.column_name AS column_name, c.data_type AS type_name, CASE WHEN c.is_nullable THEN 1 ELSE 0 END AS is_nullable, 0 AS is_identity, c.column_default AS column_default FROM duckdb_columns() c LEFT JOIN duckdb_views() v ON v.database_name = c.database_name AND v.schema_name = c.schema_name AND v.view_name = c.table_name WHERE c.database_name = current_database() AND NOT c.internal ORDER BY c.schema_name, c.table_name, c.column_index"
        }
        ConnectionKind::ClickHouseHttp => {
            "SELECT c.database AS schema_name, c.table AS object_name, multiIf(t.engine = 'MaterializedView', 'M', t.engine IN ('View', 'LiveView', 'WindowView'), 'V', 'T') AS object_kind, c.name AS column_name, c.type AS type_name, if(startsWith(c.type, 'Nullable(') OR startsWith(c.type, 'LowCardinality(Nullable('), 1, 0) AS is_nullable, 0 AS is_identity, if(c.default_kind IN ('MATERIALIZED', 'ALIAS'), 1, 0) AS is_generated, c.default_expression AS column_default FROM system.columns AS c INNER JOIN system.tables AS t ON t.database = c.database AND t.name = c.table WHERE c.database = currentDatabase() AND NOT startsWith(c.table, '.inner') ORDER BY c.table, c.position"
        }
        // Defaults are LONG values, which no expression can read.
        ConnectionKind::OracleNet => {
            "SELECT c.owner AS schema_name, c.table_name AS object_name, CASE WHEN v.view_name IS NOT NULL THEN 'V' WHEN m.mview_name IS NOT NULL THEN 'M' ELSE 'T' END AS object_kind, c.column_name AS column_name, CASE WHEN c.data_type IN ('VARCHAR2', 'NVARCHAR2', 'CHAR', 'NCHAR') THEN c.data_type || '(' || c.char_length || CASE c.char_used WHEN 'C' THEN ' CHAR' END || ')' WHEN c.data_type = 'RAW' THEN 'RAW(' || c.data_length || ')' WHEN c.data_type = 'NUMBER' AND c.data_precision IS NOT NULL THEN 'NUMBER(' || c.data_precision || CASE WHEN c.data_scale <> 0 THEN ',' || c.data_scale END || ')' ELSE c.data_type END AS type_name, CASE c.nullable WHEN 'Y' THEN 1 ELSE 0 END AS is_nullable, CASE c.identity_column WHEN 'YES' THEN 1 ELSE 0 END AS is_identity, CASE c.virtual_column WHEN 'YES' THEN 1 ELSE 0 END AS is_generated FROM all_tab_cols c LEFT JOIN all_views v ON v.owner = c.owner AND v.view_name = c.table_name LEFT JOIN all_mviews m ON m.owner = c.owner AND m.mview_name = c.table_name WHERE c.owner IN (SELECT username FROM all_users WHERE oracle_maintained = 'N' OR username = USER) AND c.hidden_column = 'NO' AND c.table_name NOT LIKE 'BIN$%' ORDER BY c.owner, c.table_name, c.column_id"
        }
        _ => return None,
    };
    Some(sql.to_string())
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use sqlly_core::{CellValue, ResultColumn};

    pub fn column(name: &str, type_name: &str) -> Column {
        Column {
            name: name.to_string(),
            type_name: type_name.to_string(),
            nullable: Some(false),
            ..Column::default()
        }
    }

    /// `customers` and `orders`, where an order may have no customer.
    pub fn shop() -> Catalog {
        let mut id = column("id", "bigint");
        id.key = Some(1);
        id.identity = true;
        let mut name = column("name", "text");
        name.comment = "Full name".to_string();
        let mut customer = column("customer_id", "bigint");
        customer.nullable = Some(true);
        let table = |name: &str, columns: Vec<Column>, comment: &str| Table {
            id: ObjectId::new("public", name),
            kind: TableKind::Table,
            columns,
            comment: comment.to_string(),
        };
        Catalog {
            engine: DatabaseType::Postgres,
            tables: vec![
                table("customers", vec![id.clone(), name], "People who buy"),
                table(
                    "orders",
                    vec![id, customer, column("total", "numeric(10,2)")],
                    "",
                ),
            ],
            routines: vec![Routine {
                id: ObjectId::new("public", "close_day"),
                kind: "Procedure",
            }],
            relations: vec![Relation {
                from: ObjectId::new("public", "orders"),
                from_columns: vec!["customer_id".to_string()],
                to: ObjectId::new("public", "customers"),
                to_columns: vec!["id".to_string()],
            }],
            keeps_comments: true,
        }
    }

    pub fn answer(columns: &[&str], rows: Vec<Vec<CellValue>>) -> ToolTable {
        ToolTable {
            columns: columns
                .iter()
                .map(|name| ResultColumn {
                    name: name.to_string(),
                    data_type: "text".to_string(),
                    nullable: true,
                })
                .collect(),
            rows,
            truncated: false,
        }
    }

    pub fn s(text: &str) -> CellValue {
        CellValue::String(text.to_string())
    }

    fn names(engine: DatabaseType, database: &str) -> Names {
        Names {
            engine,
            database: database.to_string(),
        }
    }

    #[test]
    fn finds_tables_and_columns_by_any_spelling() {
        let shop = shop();
        let orders = ObjectId::new("public", "orders");
        for text in [
            "orders",
            "Public.Orders",
            "\"public\".\"orders\"",
            "[orders]",
        ] {
            assert_eq!(shop.find(text).unwrap(), (orders.clone(), None), "{text}");
        }
        for text in [
            "orders.TOTAL",
            "public.orders.total",
            "db.public.orders.total",
        ] {
            assert_eq!(
                shop.find(text).unwrap(),
                (orders.clone(), Some("total".to_string())),
                "{text}"
            );
        }
        for text in ["", ".", "nothing", "orders.nothing", "a.b.c.d.e"] {
            assert!(
                matches!(shop.find(text), Err(DictionaryError::UnknownTarget(_))),
                "{text}"
            );
        }
    }

    #[test]
    fn a_name_in_two_schemas_is_not_guessed() {
        let mut shop = shop();
        let mut copy = shop.tables[1].clone();
        copy.id.schema = "sales".to_string();
        shop.tables.push(copy);
        assert!(matches!(
            shop.find("orders"),
            Err(DictionaryError::AmbiguousTarget { .. })
        ));
        assert!(shop.find("sales.orders").is_ok());
    }

    #[test]
    fn the_database_name_never_reaches_an_id() {
        let mysql = names(DatabaseType::MySql, "Shop_Test");
        assert_eq!(mysql.id("shop_test", "t"), ObjectId::new("", "t"));
        assert_eq!(mysql.id("other", "t"), ObjectId::new("other", "t"));
        assert_eq!(
            names(DatabaseType::Sqlite, "").id("main", "t"),
            ObjectId::new("", "t")
        );
        assert_eq!(
            names(DatabaseType::Postgres, "public").id("public", "t"),
            ObjectId::new("public", "t")
        );
    }

    #[test]
    fn columns_keep_order_and_system_objects_stay_out() {
        let rows = answer(
            &[
                "schema_name",
                "object_name",
                "object_kind",
                "column_name",
                "type_name",
                "is_nullable",
                "column_default",
            ],
            vec![
                vec![
                    s("public"),
                    s("b"),
                    s("T"),
                    s("z"),
                    s("int"),
                    CellValue::I64(0),
                    s("1"),
                ],
                vec![
                    s("public"),
                    s("b"),
                    s("T"),
                    s("a"),
                    s("int"),
                    CellValue::I64(1),
                    CellValue::Null,
                ],
                vec![
                    s("pg_catalog"),
                    s("x"),
                    s("T"),
                    s("a"),
                    s("int"),
                    CellValue::I64(1),
                    CellValue::Null,
                ],
                vec![
                    s("public"),
                    s("ext"),
                    s("V"),
                    s("a"),
                    s("int"),
                    CellValue::I64(1),
                    CellValue::Null,
                ],
                vec![
                    s("public"),
                    s("remote"),
                    s("F"),
                    s("a"),
                    s("int"),
                    CellValue::I64(1),
                    CellValue::Null,
                ],
                vec![
                    s("public"),
                    s("empty"),
                    s("T"),
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                    CellValue::Null,
                ],
            ],
        );
        let mut tables = BTreeMap::new();
        let owned = BTreeSet::from(["public.ext".to_string()]);
        add_columns(
            &mut tables,
            &rows,
            &names(DatabaseType::Postgres, "d"),
            &owned,
        );
        let found: Vec<String> = tables.keys().map(ObjectId::label).collect();
        assert_eq!(found, ["public.b", "public.empty", "public.remote"]);
        let remote = &tables[&ObjectId::new("public", "remote")];
        assert_eq!(remote.kind, TableKind::ForeignTable);
        let b = &tables[&ObjectId::new("public", "b")];
        let order: Vec<&str> = b.columns.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(order, ["z", "a"]);
        assert_eq!(b.columns[0].default.as_deref(), Some("1"));
    }

    #[test]
    fn composite_keys_stay_whole_when_rows_interleave() {
        let row = |key: &str, table: &str, from: &str, to: &str| ForeignKeyRow {
            constraint_name: key.to_string(),
            from_schema: "s".to_string(),
            from_table: table.to_string(),
            from_column: from.to_string(),
            to_schema: "s".to_string(),
            to_table: "p".to_string(),
            to_column: to.to_string(),
        };
        let found = relations(
            vec![
                row("fk", "a", "x", "k1"),
                row("fk", "b", "x", "k1"),
                row("fk", "a", "y", "k2"),
                row("fk", "b", "y", "k2"),
            ],
            &names(DatabaseType::Postgres, "d"),
        );
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|r| r.from_columns == ["x", "y"]));
        assert!(found.iter().all(|r| r.to_columns == ["k1", "k2"]));
    }

    #[test]
    fn a_new_partition_adds_no_relation() {
        let row = |key: &str, to: &str| ForeignKeyRow {
            constraint_name: key.to_string(),
            from_schema: "s".to_string(),
            from_table: "a".to_string(),
            from_column: "x".to_string(),
            to_schema: "s".to_string(),
            to_table: to.to_string(),
            to_column: "k".to_string(),
        };
        let mut keys = vec![row("fk", "p"), row("fk1", "p_2026")];
        let inherited = answer(
            &["schema_name", "object_name", "constraint_name"],
            vec![vec![s("s"), s("a"), s("fk1")]],
        );
        drop_inherited(&mut keys, &inherited);
        assert_eq!(keys.len(), 1);
        assert_eq!(keys[0].to_table, "p");
    }

    #[test]
    fn a_key_spelled_in_another_case_still_finds_its_table() {
        let tables: BTreeMap<ObjectId, Table> = shop()
            .tables
            .into_iter()
            .map(|mut t| {
                t.id.schema.clear();
                (t.id.clone(), t)
            })
            .collect();
        let mut found = vec![Relation {
            from: ObjectId::new("", "orders"),
            from_columns: vec!["Customer_ID".to_string()],
            to: ObjectId::new("", "Customers"),
            to_columns: vec!["ID".to_string()],
        }];
        respell(&mut found, &tables, DatabaseType::Sqlite);
        assert_eq!(found[0].to, ObjectId::new("", "customers"));
        assert_eq!(found[0].from_columns, ["customer_id"]);
        assert_eq!(found[0].to_columns, ["id"]);
    }

    #[test]
    fn a_default_the_login_may_not_see_is_noticed() {
        let columns = ["schema_name", "object_name", "column_name", "is_hidden"];
        let rows = |hidden: i64| {
            answer(
                &columns,
                vec![vec![s("dbo"), s("t"), s("c"), CellValue::I64(hidden)]],
            )
        };
        assert_eq!(hidden_default(&rows(0)), None);
        assert_eq!(hidden_default(&rows(1)).as_deref(), Some("dbo.t.c"));
        let sql = columns_sql(DatabaseType::SqlServer).unwrap();
        assert!(sql.contains(" AS is_hidden "));
    }

    #[test]
    fn outgoing_keys_are_those_of_one_table() {
        let mut shop = shop();
        let mut other = shop.relations[0].clone();
        other.from.name = "payments".to_string();
        shop.relations.push(other);
        assert_eq!(shop.outgoing(&shop.tables[1].id), &shop.relations[..1]);
        assert!(shop.outgoing(&shop.tables[0].id).is_empty());
    }

    #[test]
    fn cardinality_comes_from_the_keys() {
        let mut shop = shop();
        let relation = shop.relations[0].clone();
        assert!(!shop.one_to_one(&relation));
        assert!(shop.optional(&relation));
        shop.tables[1].columns[0].key = None;
        shop.tables[1].columns[1].key = Some(1);
        shop.tables[1].columns[1].nullable = Some(false);
        assert!(shop.one_to_one(&relation));
        assert!(!shop.optional(&relation));
    }

    #[test]
    fn every_catalog_read_is_judged_a_read() {
        for engine in [
            DatabaseType::SqlServer,
            DatabaseType::Postgres,
            DatabaseType::MySql,
            DatabaseType::Sqlite,
            DatabaseType::DuckDb,
            DatabaseType::ClickHouse,
            DatabaseType::Oracle,
        ] {
            let all = [
                columns_sql(engine),
                sqlite_keys_sql(engine).map(str::to_string),
                inherited_keys_sql(engine).map(str::to_string),
            ];
            for sql in all.into_iter().flatten() {
                let verdict = sqlly_intel::query::safety::classify_select_only_for(engine, &sql);
                assert!(verdict.select_only, "{engine:?}: {:?}", verdict.reason);
            }
        }
    }
}
