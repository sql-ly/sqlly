//! Relational graph mode (spec §5.2): tables + primary/unique keys + foreign
//! keys → a virtual [`super::StudioSchema`] on every SQL engine. Composite
//! FKs use every column (G12), multiple FKs between two tables are separate
//! edge types (G13), junction tables can map to edges with payload (G15),
//! untrusted/disabled FKs are flagged. Owned by slice S2.
//!
//! The inputs mirror the rows `sqlly_services::MetadataService` already
//! returns for every engine (`list_tables`, `list_all_columns` →
//! `BulkColumnRow`, `list_primary_keys` → `PrimaryKeyRow`,
//! `list_foreign_keys` → `ForeignKeyRow`). `sqlly-services` depends on this
//! crate, not the other way round, so the app converts field by field; an
//! empty schema string means "no schema" (SQLite, MySQL without a database
//! qualifier).
//!
//! Type ids are deterministic: `"schema.table"` for node types,
//! `"fk:schema.table.constraint"` for FK edge types and `"jx:schema.table"`
//! for junction edge types.

use super::identity::KeyValue;
use super::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, SchemaWarning, StudioSchema,
    TypeId,
};
use super::sqltext::is_decimal;
use sqlly_lang::graph::{TableRef, name_eq};
use sqlly_lang::sqlmodel::Dialect;
use std::collections::BTreeMap;

/// One table or view (`list_tables` / `list_views`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TableInput {
    pub schema: String,
    pub name: String,
    pub is_view: bool,
    pub estimated_rows: Option<u64>,
}

/// One column (`BulkColumnRow`), in table column order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColumnInput {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub type_name: Option<String>,
    /// `None` when the engine did not say: treated as nullable, so an
    /// unknown FK column never produces an edge from a NULL (G12).
    pub nullable: Option<bool>,
    pub is_identity: bool,
}

/// One primary-key column (`PrimaryKeyRow`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrimaryKeyInput {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub key_ordinal: i64,
}

/// One column pair of a foreign key (`ForeignKeyRow`). Rows of one
/// constraint arrive in key order; `ordinal` overrides that when the engine
/// reports it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForeignKeyInput {
    pub constraint_name: String,
    pub from_schema: String,
    pub from_table: String,
    pub from_column: String,
    pub to_schema: String,
    pub to_table: String,
    pub to_column: String,
    pub ordinal: Option<i64>,
}

/// An index, when the engine lists them. Unique indexes are the key of a
/// table without a primary key; the leading column of any index marks the
/// property `indexed` for the search bar's broad-scan warning.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexInput {
    pub schema: String,
    pub table: String,
    pub name: String,
    pub columns: Vec<String>,
    pub unique: bool,
}

/// A constraint named by its owning table.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConstraintRef {
    pub schema: String,
    pub table: String,
    pub constraint: String,
}

/// Everything [`build_schema`] reads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelationalInput {
    /// SQL family of the connection: decides which type names are wide.
    pub dialect: Dialect,
    pub tables: Vec<TableInput>,
    pub columns: Vec<ColumnInput>,
    pub primary_keys: Vec<PrimaryKeyInput>,
    pub foreign_keys: Vec<ForeignKeyInput>,
    pub indexes: Vec<IndexInput>,
    /// Disabled / `WITH NOCHECK` / `NOT VALID` foreign keys.
    pub untrusted_foreign_keys: Vec<ConstraintRef>,
    /// Some catalog rows were hidden by permissions (G04).
    pub partial: bool,
}

impl RelationalInput {
    pub fn new(dialect: Dialect) -> Self {
        Self {
            dialect,
            tables: Vec::new(),
            columns: Vec::new(),
            primary_keys: Vec::new(),
            foreign_keys: Vec::new(),
            indexes: Vec::new(),
            untrusted_foreign_keys: Vec::new(),
            partial: false,
        }
    }
}

fn opt_schema(s: &str) -> Option<&str> {
    (!s.is_empty()).then_some(s)
}

/// `schema.table` (or `table`), the node type id.
pub fn table_type_id(schema: &str, table: &str) -> TypeId {
    match opt_schema(schema) {
        Some(s) => TypeId::new(format!("{s}.{table}")),
        None => TypeId::new(table),
    }
}

/// `fk:schema.table.constraint`, the FK edge type id.
pub fn fk_type_id(schema: &str, table: &str, constraint: &str) -> TypeId {
    TypeId::new(format!(
        "fk:{}.{constraint}",
        table_type_id(schema, table).as_str()
    ))
}

/// `jx:schema.table`, the junction edge type id.
pub fn junction_type_id(schema: &str, table: &str) -> TypeId {
    TypeId::new(format!("jx:{}", table_type_id(schema, table).as_str()))
}

/// The value class of a column type, for typing search values and keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Int,
    Decimal,
    Float,
    Text,
    Uuid,
    Temporal,
    Bytes,
    Bool,
    /// JSON, XML, spatial, arrays and anything unrecognised.
    Other,
}

fn type_base(data_type: &str) -> String {
    let t = data_type.trim().to_ascii_lowercase();
    // `nullable(int32)` (ClickHouse), `low_cardinality(...)`.
    t.strip_prefix("nullable(")
        .or_else(|| t.strip_prefix("lowcardinality("))
        .map(|s| s.trim_end_matches(')').to_string())
        .unwrap_or(t)
}

/// Classify an engine type name. Unknown types are [`ValueKind::Other`].
pub fn value_kind(data_type: &str) -> ValueKind {
    let t = type_base(data_type);
    let head = t.split(['(', ' ']).next().unwrap_or("");
    match head {
        "int" | "integer" | "bigint" | "smallint" | "tinyint" | "mediumint" | "int2" | "int4"
        | "int8" | "serial" | "bigserial" | "smallserial" | "int16" | "int32" | "int64"
        | "uint8" | "uint16" | "uint32" | "uint64" | "byteint" => ValueKind::Int,
        "decimal" | "numeric" | "number" | "money" | "smallmoney" | "dec" | "decimal32"
        | "decimal64" | "decimal128" | "bignumeric" => ValueKind::Decimal,
        "float" | "real" | "double" | "float4" | "float8" | "float32" | "float64"
        | "binary_float" | "binary_double" => ValueKind::Float,
        "bit" if !t.contains('(') || t.starts_with("bit(1)") => ValueKind::Bool,
        "bool" | "boolean" => ValueKind::Bool,
        "uuid" | "uniqueidentifier" => ValueKind::Uuid,
        "date" | "datetime" | "datetime2" | "smalldatetime" | "datetimeoffset" | "time"
        | "timestamp" | "timestamptz" | "timetz" | "datetime64" | "date32" | "interval" => {
            ValueKind::Temporal
        }
        "binary" | "varbinary" | "bytea" | "blob" | "longblob" | "mediumblob" | "tinyblob"
        | "image" | "raw" | "rowversion" => ValueKind::Bytes,
        "char" | "nchar" | "varchar" | "nvarchar" | "varchar2" | "nvarchar2" | "text" | "ntext"
        | "tinytext" | "mediumtext" | "longtext" | "citext" | "string" | "character" | "bpchar"
        | "clob" | "nclob" | "name" | "fixedstring" | "enum" | "sysname" => ValueKind::Text,
        _ => ValueKind::Other,
    }
}

/// Values worth fetching only on inspection: LOB text and binary, JSON,
/// XML, semi-structured and spatial types. Plain `TEXT` is wide only where
/// it is a LOB type (SQL Server, MySQL); on PostgreSQL, SQLite and DuckDB it
/// is the ordinary string type and stays light.
pub fn is_wide_type(dialect: Dialect, data_type: &str) -> bool {
    let t = type_base(data_type);
    let head = t.split(['(', ' ']).next().unwrap_or("");
    if t.contains("(max)") {
        return true;
    }
    match head {
        "text" => matches!(dialect, Dialect::SqlServer | Dialect::MySql),
        "ntext" | "image" | "tinytext" | "mediumtext" | "longtext" | "blob" | "tinyblob"
        | "mediumblob" | "longblob" | "clob" | "nclob" | "dbclob" | "bytea" | "json" | "jsonb"
        | "xml" | "xmltype" | "variant" | "object" | "array" | "geometry" | "geography"
        | "sql_variant" | "vector" | "bfile" => true,
        // Oracle LONG / LONG RAW.
        "long" => true,
        _ => t.ends_with("[]"),
    }
}

/// Text that can serve as a caption.
fn is_caption_type(data_type: Option<&str>) -> bool {
    data_type.is_none_or(|t| value_kind(t) == ValueKind::Text && !type_base(t).contains("clob"))
}

/// Pick a caption column: a well-known name column, else `<Table>Name`,
/// else any column ending in `name`, all textual. `None` means "use the
/// key".
pub fn caption_column(table: &str, properties: &[PropertyInfo]) -> Option<String> {
    const NAMES: [&str; 12] = [
        "name",
        "display_name",
        "displayname",
        "title",
        "full_name",
        "fullname",
        "label",
        "caption",
        "username",
        "user_name",
        "email",
        "code",
    ];
    let norm = |s: &str| s.to_ascii_lowercase();
    let textual: Vec<&PropertyInfo> = properties
        .iter()
        .filter(|p| is_caption_type(p.data_type.as_deref()))
        .collect();
    let table_l = norm(table);
    let singular = table_l.strip_suffix('s').unwrap_or(&table_l).to_string();
    for want in NAMES {
        if let Some(p) = textual.iter().find(|p| norm(&p.name) == want) {
            return Some(p.name.clone());
        }
    }
    for p in &textual {
        let n = norm(&p.name);
        for t in [&table_l, &singular] {
            if n == format!("{t}name") || n == format!("{t}_name") {
                return Some(p.name.clone());
            }
        }
    }
    textual
        .iter()
        .find(|p| norm(&p.name).ends_with("name"))
        .map(|p| p.name.clone())
}

/// Parse a typed key component from search text for a column of `kind`.
/// `None` when the text does not fit the type.
pub fn key_value_for(kind: ValueKind, text: &str) -> Option<KeyValue> {
    match kind {
        ValueKind::Int => text.parse::<i64>().ok().map(KeyValue::Int),
        ValueKind::Decimal | ValueKind::Float => {
            is_decimal(text).then(|| KeyValue::Decimal(text.to_string()))
        }
        ValueKind::Uuid => {
            let t = text.trim_matches(['{', '}']).to_ascii_lowercase();
            let ok = t.len() == 36
                && t.char_indices().all(|(i, c)| match i {
                    8 | 13 | 18 | 23 => c == '-',
                    _ => c.is_ascii_hexdigit(),
                });
            ok.then_some(KeyValue::Uuid(t))
        }
        ValueKind::Temporal => looks_temporal(text).then(|| KeyValue::Temporal(text.to_string())),
        ValueKind::Bool => match text.to_ascii_lowercase().as_str() {
            "true" | "1" => Some(KeyValue::Bool(true)),
            "false" | "0" => Some(KeyValue::Bool(false)),
            _ => None,
        },
        ValueKind::Bytes => {
            let h = text
                .strip_prefix("0x")
                .or_else(|| text.strip_prefix("0X"))
                .unwrap_or(text);
            (h.len().is_multiple_of(2) && h.bytes().all(|b| b.is_ascii_hexdigit()))
                .then(|| KeyValue::Bytes(h.to_ascii_lowercase()))
        }
        ValueKind::Text | ValueKind::Other => Some(KeyValue::Text(text.to_string())),
    }
}

/// `YYYY-MM-DD`, optionally followed by `T`/space and a time.
pub fn looks_temporal(text: &str) -> bool {
    let b = text.as_bytes();
    let date = b.len() >= 10
        && b[..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit);
    if !date {
        // Time only: `HH:MM[:SS]`.
        return b.len() >= 5
            && b[..2].iter().all(u8::is_ascii_digit)
            && b[2] == b':'
            && b[3..5].iter().all(u8::is_ascii_digit)
            && b[5..]
                .iter()
                .all(|c| c.is_ascii_digit() || matches!(c, b':' | b'.'));
    }
    let rest = &text[10..];
    rest.is_empty()
        || ((rest.starts_with('T') || rest.starts_with(' '))
            && rest[1..]
                .bytes()
                .all(|c| c.is_ascii_digit() || matches!(c, b':' | b'.' | b'+' | b'-' | b'Z')))
}

/// One foreign key, regrouped from its column rows.
#[derive(Debug, Clone)]
struct FkGroup {
    constraint: String,
    from: (String, String),
    to: (String, String),
    from_columns: Vec<String>,
    to_columns: Vec<String>,
}

fn group_foreign_keys(rows: &[ForeignKeyInput]) -> Vec<FkGroup> {
    // (from schema, from table, constraint) → rows in arrival order.
    let mut order: Vec<(String, String, String)> = Vec::new();
    let mut by_key: BTreeMap<(String, String, String), Vec<&ForeignKeyInput>> = BTreeMap::new();
    for r in rows {
        let k = (
            r.from_schema.clone(),
            r.from_table.clone(),
            r.constraint_name.clone(),
        );
        if !by_key.contains_key(&k) {
            order.push(k.clone());
        }
        by_key.entry(k).or_default().push(r);
    }
    order
        .into_iter()
        .map(|k| {
            let mut cols = by_key.remove(&k).unwrap_or_default();
            // Stable: rows without an ordinal keep arrival order.
            cols.sort_by_key(|r| r.ordinal.unwrap_or(i64::MAX));
            let first = cols[0];
            FkGroup {
                constraint: k.2,
                from: (first.from_schema.clone(), first.from_table.clone()),
                to: (first.to_schema.clone(), first.to_table.clone()),
                from_columns: cols.iter().map(|r| r.from_column.clone()).collect(),
                to_columns: cols.iter().map(|r| r.to_column.clone()).collect(),
            }
        })
        .collect()
}

fn same_table(a: (&str, &str), b: (&str, &str)) -> bool {
    name_eq(a.0, b.0) && name_eq(a.1, b.1)
}

/// Build the relational schema. Node types are sorted by id, edge types by
/// id, so the same catalog always yields the same schema.
pub fn build_schema(input: &RelationalInput) -> StudioSchema {
    let mut schema = StudioSchema {
        partial: input.partial,
        ..StudioSchema::default()
    };
    if input.partial {
        schema.warnings.push(SchemaWarning::PartialMetadata {
            detail: "some tables or keys are hidden by permissions".into(),
        });
    }

    let mut tables: Vec<&TableInput> = input.tables.iter().collect();
    tables.sort_by(|a, b| (&a.schema, &a.name).cmp(&(&b.schema, &b.name)));
    tables.dedup_by(|a, b| same_table((&a.schema, &a.name), (&b.schema, &b.name)));

    for t in &tables {
        let tk = (t.schema.as_str(), t.name.as_str());
        let id = table_type_id(&t.schema, &t.name);

        let mut pk: Vec<&PrimaryKeyInput> = input
            .primary_keys
            .iter()
            .filter(|p| same_table((&p.schema, &p.table), tk))
            .collect();
        pk.sort_by_key(|p| p.key_ordinal);
        let mut key: Vec<String> = pk.iter().map(|p| p.column.clone()).collect();

        let mut properties: Vec<PropertyInfo> = input
            .columns
            .iter()
            .filter(|c| same_table((&c.schema, &c.table), tk))
            .map(|c| PropertyInfo {
                name: c.column.clone(),
                data_type: c.type_name.clone(),
                nullable: c.nullable.unwrap_or(true),
                wide: c
                    .type_name
                    .as_deref()
                    .is_some_and(|ty| is_wide_type(input.dialect, ty)),
                indexed: false,
            })
            .collect();

        let indexes: Vec<&IndexInput> = input
            .indexes
            .iter()
            .filter(|i| same_table((&i.schema, &i.table), tk) && !i.columns.is_empty())
            .collect();
        if key.is_empty() {
            // A unique index whose columns are all NOT NULL identifies a row;
            // prefer the narrowest, then the name, for determinism.
            let not_null = |c: &String| {
                properties
                    .iter()
                    .find(|p| name_eq(&p.name, c))
                    .is_some_and(|p| !p.nullable)
            };
            let mut uniques: Vec<&&IndexInput> = indexes
                .iter()
                .filter(|i| i.unique && i.columns.iter().all(not_null))
                .collect();
            uniques.sort_by(|a, b| (a.columns.len(), &a.name).cmp(&(b.columns.len(), &b.name)));
            if let Some(u) = uniques.first() {
                key = u.columns.clone();
            }
        }
        for p in &mut properties {
            p.indexed = key.first().is_some_and(|k| name_eq(k, &p.name))
                || indexes
                    .iter()
                    .any(|i| i.columns.first().is_some_and(|c| name_eq(c, &p.name)));
        }

        if key.is_empty() {
            schema.warnings.push(SchemaWarning::NoStableKey {
                type_id: id.clone(),
            });
        }
        let caption = caption_column(&t.name, &properties);
        schema.node_types.push(NodeTypeDef {
            id,
            name: t.name.clone(),
            source: NodeSource::Table {
                table: TableRef::new(opt_schema(&t.schema), &t.name),
            },
            editable: !key.is_empty() && !t.is_view,
            key,
            caption,
            properties,
            estimated_rows: t.estimated_rows,
        });
    }

    let fks = group_foreign_keys(&input.foreign_keys);
    let find_node = |schema_name: &str, table: &str| {
        tables
            .iter()
            .find(|t| same_table((&t.schema, &t.name), (schema_name, table)))
            .map(|t| table_type_id(&t.schema, &t.name))
    };

    for fk in &fks {
        let (Some(from_id), Some(to_id)) = (
            find_node(&fk.from.0, &fk.from.1),
            find_node(&fk.to.0, &fk.to.1),
        ) else {
            schema.partial = true;
            schema.warnings.push(SchemaWarning::PartialMetadata {
                detail: format!(
                    "foreign key {} references a table that is not visible",
                    fk.constraint
                ),
            });
            continue;
        };
        let from_type = schema.node_type(&from_id).cloned();
        let nullable = fk.from_columns.iter().any(|c| {
            from_type
                .as_ref()
                .and_then(|t| t.property(c))
                .is_none_or(|p| p.nullable)
        });
        let trusted = !input.untrusted_foreign_keys.iter().any(|u| {
            same_table((&u.schema, &u.table), (&fk.from.0, &fk.from.1))
                && name_eq(&u.constraint, &fk.constraint)
        });
        let id = fk_type_id(&fk.from.0, &fk.from.1, &fk.constraint);
        if !trusted {
            schema.warnings.push(SchemaWarning::UntrustedForeignKey {
                type_id: id.clone(),
            });
        }
        schema.edge_types.push(EdgeTypeDef {
            name: format!("{} → {} ({})", fk.from.1, fk.to.1, fk.constraint),
            id,
            kind: EdgeTypeKind::ForeignKey {
                constraint: fk.constraint.clone(),
                from_columns: fk.from_columns.clone(),
                to_columns: fk.to_columns.clone(),
                nullable,
                trusted,
            },
            endpoints: vec![(from_id, to_id)],
            observed_endpoints: Vec::new(),
            properties: Vec::new(),
            key: Vec::new(),
        });
    }

    for node in schema.node_types.clone() {
        if let Some(jx) = junction_edge(&node, &fks, &find_node) {
            schema.edge_types.push(jx);
        }
    }

    schema.edge_types.sort_by(|a, b| a.id.cmp(&b.id));
    schema
}

/// A table whose key is exactly the union of two foreign keys' columns is a
/// junction: offered as a direct relationship (payload columns become edge
/// properties) in addition to staying a node type (G15).
fn junction_edge(
    node: &NodeTypeDef,
    fks: &[FkGroup],
    find_node: &dyn Fn(&str, &str) -> Option<TypeId>,
) -> Option<EdgeTypeDef> {
    let NodeSource::Table { table } = &node.source else {
        return None;
    };
    if node.key.len() < 2 {
        return None;
    }
    let schema_name = table.schema.clone().unwrap_or_default();
    let in_key = |c: &String| node.key.iter().any(|k| name_eq(k, c));
    let mut own: Vec<&FkGroup> = fks
        .iter()
        .filter(|f| {
            same_table((&f.from.0, &f.from.1), (&schema_name, &table.name))
                && f.from_columns.iter().all(in_key)
        })
        .collect();
    if own.len() != 2 {
        return None;
    }
    let covers = |k: &String| {
        own.iter()
            .filter(|f| f.from_columns.iter().any(|c| name_eq(c, k)))
            .count()
            == 1
    };
    if !node.key.iter().all(covers) {
        return None;
    }
    // Source = the FK holding the first key column.
    let first = &node.key[0];
    if !own[0].from_columns.iter().any(|c| name_eq(c, first)) {
        own.swap(0, 1);
    }
    let (src, tgt) = (own[0], own[1]);
    let src_id = find_node(&src.to.0, &src.to.1)?;
    let tgt_id = find_node(&tgt.to.0, &tgt.to.1)?;
    let pairs = |f: &FkGroup| {
        f.from_columns
            .iter()
            .cloned()
            .zip(f.to_columns.iter().cloned())
            .collect::<Vec<_>>()
    };
    let payload: Vec<PropertyInfo> = node
        .properties
        .iter()
        .filter(|p| !in_key(&p.name))
        .cloned()
        .collect();
    Some(EdgeTypeDef {
        id: junction_type_id(&schema_name, &table.name),
        name: format!("{} → {} ({})", src.to.1, tgt.to.1, table.name),
        kind: EdgeTypeKind::Junction {
            table: table.clone(),
            source_columns: pairs(src),
            target_columns: pairs(tgt),
            row_key: node.key.clone(),
        },
        endpoints: vec![(src_id, tgt_id)],
        observed_endpoints: Vec::new(),
        properties: payload,
        key: node.key.clone(),
    })
}

#[cfg(test)]
#[path = "relational_tests.rs"]
pub(crate) mod tests;
