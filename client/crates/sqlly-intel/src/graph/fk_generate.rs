//! Generate a property graph from foreign keys (feature 7).
//!
//! Input is the catalog metadata the schema tree and ER diagram already load
//! (columns, primary keys, foreign-key column pairs) folded into an
//! [`FkSchema`]. [`infer_graph`] turns it into a draft [`PropertyGraph`]:
//!
//! - **Junction tables** (exactly two foreign keys, not referenced by any other
//!   table, and keyed by those foreign keys, keyless, or a single surrogate
//!   key with at most [`JUNCTION_MAX_EXTRA_COLUMNS`] other columns) become
//!   edge tables between the two referenced tables; their remaining columns
//!   become edge properties.
//! - **Every other table with a primary key** becomes a vertex table whose
//!   label carries every column as a property.
//! - **Every foreign key on a vertex table** becomes an edge table over the
//!   same table: source = the row itself (its primary key), destination = the
//!   referenced row. This is how SQL/PGQ models a many-to-one link without a
//!   separate link table.
//!
//! [`draft_script`] renders the draft for a graph target: `CREATE PROPERTY
//! GRAPH` for SQL/PGQ engines (through the engine's [`GraphSqlGen`]), a
//! node/edge table migration with copy statements for SQL Server, and
//! `create_graph`/labels plus load statements for Apache AGE. Nothing here
//! executes anything: the UI opens the script in an editor tab for review.

use serde::{Deserialize, Serialize};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};
use sqlly_lang::sqlmodel::{DatabaseType, Dialect};

use super::catalog::{CatalogQuery, CatalogResult, result_by_id};
use super::registry::graph_engine;
use super::sqlgen::{GraphGenError, quote_ident};
use super::target::GraphTarget;

/// Junction tables with a single surrogate key may carry at most this many
/// columns besides the key and the two foreign keys; beyond that the table is
/// more likely an entity with two parents than a link between them.
pub const JUNCTION_MAX_EXTRA_COLUMNS: usize = 3;

// ---- input -----------------------------------------------------------------

/// One catalog column row (schema, table, column, type, nullability).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FkColumnRow {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub data_type: Option<String>,
    pub nullable: Option<bool>,
}

/// One primary-key column row with its 1-based ordinal in the key.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FkPrimaryKeyRow {
    pub schema: String,
    pub table: String,
    pub column: String,
    pub ordinal: i64,
}

/// One foreign-key column pair; compound keys share `constraint`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FkForeignKeyRow {
    pub constraint: String,
    pub from_schema: String,
    pub from_table: String,
    pub from_column: String,
    pub to_schema: String,
    pub to_table: String,
    pub to_column: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FkColumn {
    pub name: String,
    pub data_type: Option<String>,
    pub nullable: Option<bool>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FkConstraint {
    pub name: String,
    pub columns: Vec<String>,
    pub references: TableRef,
    pub referenced_columns: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FkTable {
    pub table: TableRef,
    /// Ordinal order.
    pub columns: Vec<FkColumn>,
    /// Key order; empty when the table has no primary key.
    pub primary_key: Vec<String>,
    pub foreign_keys: Vec<FkConstraint>,
}

impl FkTable {
    fn column_index(&self, name: &str) -> usize {
        self.columns
            .iter()
            .position(|c| name_eq(&c.name, name))
            .unwrap_or(usize::MAX)
    }

    fn data_type(&self, name: &str) -> Option<String> {
        self.columns
            .iter()
            .find(|c| name_eq(&c.name, name))
            .and_then(|c| c.data_type.clone())
    }
}

/// Tables, keys and foreign keys of one database.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FkSchema {
    pub tables: Vec<FkTable>,
}

fn table_ref(schema: &str, name: &str) -> TableRef {
    TableRef::new((!schema.is_empty()).then_some(schema), name)
}

fn same_table(a: &TableRef, b: &TableRef) -> bool {
    name_eq(&a.name, &b.name)
        && match (&a.schema, &b.schema) {
            (Some(x), Some(y)) => name_eq(x, y),
            (None, None) => true,
            _ => false,
        }
}

impl FkSchema {
    /// Fold flat catalog rows into tables. Tables are kept in first-seen
    /// order of `columns`; tables that appear only in key rows are added too.
    /// Foreign keys whose rows disagree on the referenced table are split by
    /// (constraint, referencing table, referenced table).
    pub fn from_rows(
        columns: &[FkColumnRow],
        primary_keys: &[FkPrimaryKeyRow],
        foreign_keys: &[FkForeignKeyRow],
    ) -> Self {
        let mut schema = FkSchema::default();
        for c in columns {
            let t = schema.table_mut_or_insert(table_ref(&c.schema, &c.table));
            if !t.columns.iter().any(|x| name_eq(&x.name, &c.column)) {
                t.columns.push(FkColumn {
                    name: c.column.clone(),
                    data_type: c.data_type.clone(),
                    nullable: c.nullable,
                });
            }
        }
        let mut pks: Vec<&FkPrimaryKeyRow> = primary_keys.iter().collect();
        pks.sort_by_key(|p| p.ordinal);
        for p in pks {
            let t = schema.table_mut_or_insert(table_ref(&p.schema, &p.table));
            if !t.primary_key.iter().any(|k| name_eq(k, &p.column)) {
                t.primary_key.push(p.column.clone());
            }
        }
        for f in foreign_keys {
            let from = table_ref(&f.from_schema, &f.from_table);
            let to = table_ref(&f.to_schema, &f.to_table);
            schema.table_mut_or_insert(to.clone());
            let t = schema.table_mut_or_insert(from);
            match t
                .foreign_keys
                .iter_mut()
                .find(|k| k.name == f.constraint && same_table(&k.references, &to))
            {
                Some(k) => {
                    k.columns.push(f.from_column.clone());
                    k.referenced_columns.push(f.to_column.clone());
                }
                None => t.foreign_keys.push(FkConstraint {
                    name: f.constraint.clone(),
                    columns: vec![f.from_column.clone()],
                    references: to,
                    referenced_columns: vec![f.to_column.clone()],
                }),
            }
        }
        schema
    }

    fn table_mut_or_insert(&mut self, t: TableRef) -> &mut FkTable {
        match self.tables.iter().position(|x| same_table(&x.table, &t)) {
            Some(i) => &mut self.tables[i],
            None => {
                self.tables.push(FkTable {
                    table: t,
                    ..FkTable::default()
                });
                self.tables.last_mut().expect("just pushed")
            }
        }
    }

    pub fn table(&self, t: &TableRef) -> Option<&FkTable> {
        self.tables.iter().find(|x| same_table(&x.table, t))
    }

    /// Replace column types with the exact ones from
    /// [`exact_column_type_queries`]. Columns the results do not mention keep
    /// the type they had.
    pub fn apply_exact_types(&mut self, results: &[CatalogResult<'_>]) {
        let Some(r) = result_by_id(results, EXACT_TYPES_QUERY_ID) else {
            return;
        };
        for row in r.rows {
            let (Some(table), Some(column), Some(ty)) = (
                r.text(row, "table_name"),
                r.text(row, "column_name"),
                r.text(row, "data_type"),
            ) else {
                continue;
            };
            let schema = r.text(row, "schema_name").unwrap_or_default();
            let t = table_ref(&schema, &table);
            let Some(ft) = self.tables.iter_mut().find(|x| same_table(&x.table, &t)) else {
                continue;
            };
            if let Some(c) = ft.columns.iter_mut().find(|c| name_eq(&c.name, &column)) {
                c.data_type = Some(ty);
            }
        }
    }
}

const EXACT_TYPES_QUERY_ID: &str = "fk_generate.exact_types";

/// Queries for each column's full declared type, for engines whose bulk
/// column listing leaves out lengths and precision (PostgreSQL's
/// `information_schema.data_type` says `character varying` for every
/// `varchar(n)`). SQL/PGQ on PostgreSQL needs the exact type to tell whether
/// two same-named properties agree. Empty when the listing is already exact
/// enough. Feed the results to [`FkSchema::apply_exact_types`].
pub fn exact_column_type_queries(db: DatabaseType) -> Vec<CatalogQuery> {
    match db {
        DatabaseType::Postgres => vec![CatalogQuery::new(
            EXACT_TYPES_QUERY_ID,
            "SELECT n.nspname AS schema_name, c.relname AS table_name, a.attname AS column_name, \
             pg_catalog.format_type(a.atttypid, a.atttypmod) || \
             CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation \
             THEN ' COLLATE ' || pg_catalog.quote_ident(co.collname) ELSE '' END AS data_type \
             FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid \
             LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation \
             WHERE c.relkind IN ('r', 'p', 'v', 'm', 'f') AND a.attnum > 0 AND NOT a.attisdropped \
             AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
             AND n.nspname NOT LIKE 'pg\\_toast%' \
             ORDER BY n.nspname, c.relname, a.attnum",
        )],
        _ => Vec::new(),
    }
}

// ---- options and output -----------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum LabelStyle {
    /// `order_items` → `OrderItem`, `people` → `Person`… (PascalCase, last
    /// word singular).
    #[default]
    Singular,
    /// The table name exactly as it is.
    TableName,
}

/// What a table should become, overriding the inference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TableRole {
    Vertex,
    Edge,
    Skip,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FkGenerateOptions {
    pub graph_name: String,
    pub graph_schema: Option<String>,
    /// Restrict to these tables (`None` = every table in the schema).
    pub include: Option<Vec<TableRef>>,
    pub detect_junctions: bool,
    pub label_style: LabelStyle,
    pub overrides: Vec<(TableRef, TableRole)>,
}

impl Default for FkGenerateOptions {
    fn default() -> Self {
        Self {
            graph_name: "graph".to_string(),
            graph_schema: None,
            include: None,
            detect_junctions: true,
            label_style: LabelStyle::Singular,
            overrides: Vec::new(),
        }
    }
}

/// Why an element of the draft exists (shown in the review dialog).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElementOrigin {
    /// A table with a primary key.
    Vertex { alias: String, table: TableRef },
    /// A link table with two foreign keys.
    JunctionEdge {
        alias: String,
        table: TableRef,
        source_constraint: String,
        destination_constraint: String,
    },
    /// One foreign key on a vertex table.
    ForeignKeyEdge {
        alias: String,
        table: TableRef,
        constraint: String,
    },
}

impl ElementOrigin {
    pub fn alias(&self) -> &str {
        match self {
            ElementOrigin::Vertex { alias, .. }
            | ElementOrigin::JunctionEdge { alias, .. }
            | ElementOrigin::ForeignKeyEdge { alias, .. } => alias,
        }
    }

    pub fn table(&self) -> &TableRef {
        match self {
            ElementOrigin::Vertex { table, .. }
            | ElementOrigin::JunctionEdge { table, .. }
            | ElementOrigin::ForeignKeyEdge { table, .. } => table,
        }
    }
}

/// Something the user should know about the draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum FkWarning {
    /// No primary key and not a link table: left out.
    NoPrimaryKey { table: TableRef },
    /// The foreign key points at a table that is not a vertex table (excluded,
    /// skipped, or keyless), so it produced no edge.
    ReferencedTableNotVertex {
        table: TableRef,
        constraint: String,
        references: TableRef,
    },
    /// A link table without a primary key: its edge key is its foreign-key
    /// columns, which must be unique for the graph to be valid.
    JunctionWithoutKey { table: TableRef },
    /// A link table whose endpoints are not both vertex tables became a
    /// vertex table instead.
    JunctionDemoted { table: TableRef },
    /// The user asked for an edge but the table does not have exactly two
    /// foreign keys to vertex tables.
    CannotBeEdge { table: TableRef },
}

impl FkWarning {
    /// Stable i18n key suffix (`graph.fk_generate.warning.<key>`).
    pub fn key(&self) -> &'static str {
        match self {
            FkWarning::NoPrimaryKey { .. } => "no_primary_key",
            FkWarning::ReferencedTableNotVertex { .. } => "referenced_table_not_vertex",
            FkWarning::JunctionWithoutKey { .. } => "junction_without_key",
            FkWarning::JunctionDemoted { .. } => "junction_demoted",
            FkWarning::CannotBeEdge { .. } => "cannot_be_edge",
        }
    }

    pub fn table(&self) -> &TableRef {
        match self {
            FkWarning::NoPrimaryKey { table }
            | FkWarning::ReferencedTableNotVertex { table, .. }
            | FkWarning::JunctionWithoutKey { table }
            | FkWarning::JunctionDemoted { table }
            | FkWarning::CannotBeEdge { table } => table,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FkGraphDraft {
    pub graph: PropertyGraph,
    pub origins: Vec<ElementOrigin>,
    pub warnings: Vec<FkWarning>,
}

impl FkGraphDraft {
    pub fn origin(&self, alias: &str) -> Option<&ElementOrigin> {
        self.origins.iter().find(|o| name_eq(o.alias(), alias))
    }
}

// ---- naming ------------------------------------------------------------------

/// Split an identifier into words on `_`, `-`, spaces, dots and camelCase
/// boundaries (`OrderItems` → `Order`, `Items`; `HTTPLog` → `HTTP`, `Log`).
fn words(s: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for part in s.split(['_', '-', ' ', '.']) {
        let chars: Vec<char> = part.chars().collect();
        let mut cur = String::new();
        for (i, &c) in chars.iter().enumerate() {
            let boundary = i > 0
                && c.is_uppercase()
                && (chars[i - 1].is_lowercase()
                    || chars[i - 1].is_ascii_digit()
                    || chars.get(i + 1).is_some_and(|n| n.is_lowercase())
                        && chars[i - 1].is_uppercase());
            if boundary && !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
            cur.push(c);
        }
        if !cur.is_empty() {
            out.push(cur);
        }
    }
    out
}

fn capitalize(w: &str) -> String {
    let lower = w.to_lowercase();
    let mut c = lower.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Singular of one lower-case English word, for the common table-name
/// plurals. Leaves words it does not recognise alone.
pub fn singularize(word: &str) -> String {
    let lower = word.to_lowercase();
    const IRREGULAR: &[(&str, &str)] = &[
        ("people", "person"),
        ("children", "child"),
        ("men", "man"),
        ("women", "woman"),
        ("mice", "mouse"),
        ("geese", "goose"),
        ("data", "data"),
        ("series", "series"),
        ("species", "species"),
        ("news", "news"),
        ("status", "status"),
        ("address", "address"),
        ("movies", "movie"),
        ("cookies", "cookie"),
    ];
    if let Some((_, s)) = IRREGULAR.iter().find(|(p, _)| *p == lower) {
        return (*s).to_string();
    }
    let n = lower.len();
    if n > 3 && lower.ends_with("ies") {
        return format!("{}y", &lower[..n - 3]);
    }
    for suffix in ["sses", "shes", "ches", "xes", "zzes", "uses"] {
        if lower.ends_with(suffix) {
            return lower[..n - 2].to_string();
        }
    }
    if n > 3
        && lower.ends_with('s')
        && !lower.ends_with("ss")
        && !lower.ends_with("us")
        && !lower.ends_with("is")
    {
        return lower[..n - 1].to_string();
    }
    lower
}

/// `order_items` → `OrderItem` (Singular) or `order_items` (TableName).
pub fn label_for_table(name: &str, style: LabelStyle) -> String {
    match style {
        LabelStyle::TableName => name.to_string(),
        LabelStyle::Singular => {
            let ws = words(name);
            if ws.is_empty() {
                return name.to_string();
            }
            let last = ws.len() - 1;
            ws.iter()
                .enumerate()
                .map(|(i, w)| {
                    if i == last {
                        capitalize(&singularize(w))
                    } else {
                        capitalize(w)
                    }
                })
                .collect()
        }
    }
}

/// The foreign-key column without its key suffix: `customer_id` →
/// `customer`, `ManagerID` → `Manager`, `ship_via` → `ship_via`. `None` when
/// nothing is left (`id`).
fn column_stem(col: &str) -> Option<String> {
    let ws = words(col);
    let is_suffix = |w: &str| {
        ["id", "key", "fk", "no"]
            .iter()
            .any(|s| w.eq_ignore_ascii_case(s))
    };
    let kept: &[String] = match ws.split_last() {
        None => return None,
        Some((last, rest)) if !rest.is_empty() && is_suffix(last) => rest,
        Some((last, rest)) if rest.is_empty() && last.eq_ignore_ascii_case("id") => return None,
        _ => &ws,
    };
    Some(kept.join("_"))
}

fn unique_name(taken: &[String], base: &str) -> String {
    if !taken.iter().any(|t| name_eq(t, base)) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}_{n}"))
        .find(|c| !taken.iter().any(|t| name_eq(t, c)))
        .expect("an unused suffix exists")
}

fn unique_label(taken: &[String], base: &str) -> String {
    if !taken.iter().any(|t| name_eq(t, base)) {
        return base.to_string();
    }
    (2..)
        .map(|n| format!("{base}{n}"))
        .find(|c| !taken.iter().any(|t| name_eq(t, c)))
        .expect("an unused suffix exists")
}

// ---- inference -------------------------------------------------------------

fn role_override(opts: &FkGenerateOptions, t: &TableRef) -> Option<TableRole> {
    opts.overrides
        .iter()
        .find(|(r, _)| same_table(r, t))
        .map(|(_, role)| *role)
}

fn is_included(opts: &FkGenerateOptions, t: &TableRef) -> bool {
    match &opts.include {
        None => true,
        Some(list) => list.iter().any(|r| same_table(r, t)),
    }
}

fn column_in(cols: &[String], c: &str) -> bool {
    cols.iter().any(|x| name_eq(x, c))
}

/// Junction shape: exactly two foreign keys, nobody references it, and keyed
/// by them (or keyless, or a lean surrogate key).
fn looks_like_junction(t: &FkTable, included: &[&FkTable]) -> bool {
    if t.foreign_keys.len() != 2 {
        return false;
    }
    let referenced = included.iter().any(|o| {
        !same_table(&o.table, &t.table)
            && o.foreign_keys
                .iter()
                .any(|k| same_table(&k.references, &t.table))
    });
    if referenced {
        return false;
    }
    let fk_cols: Vec<String> = t
        .foreign_keys
        .iter()
        .flat_map(|k| k.columns.iter().cloned())
        .collect();
    if t.primary_key.is_empty() || t.primary_key.iter().all(|k| column_in(&fk_cols, k)) {
        return true;
    }
    if t.primary_key.len() == 1 {
        let extra = t
            .columns
            .iter()
            .filter(|c| !column_in(&fk_cols, &c.name) && !column_in(&t.primary_key, &c.name))
            .count();
        return extra <= JUNCTION_MAX_EXTRA_COLUMNS;
    }
    false
}

fn property(t: &FkTable, name: &str) -> PropertyDef {
    PropertyDef {
        name: name.to_string(),
        expression: None,
        data_type: t.data_type(name),
    }
}

/// Infer a draft property graph from the schema's keys. See the module docs.
pub fn infer_graph(schema: &FkSchema, opts: &FkGenerateOptions) -> FkGraphDraft {
    let mut draft = FkGraphDraft::default();
    let mut graph = PropertyGraph::new(&opts.graph_name);
    graph.schema = opts.graph_schema.clone();

    let included: Vec<&FkTable> = schema
        .tables
        .iter()
        .filter(|t| is_included(opts, &t.table))
        .filter(|t| role_override(opts, &t.table) != Some(TableRole::Skip))
        .collect();

    // Pass 1: classify.
    enum Kind {
        Vertex,
        Junction,
    }
    let mut kinds: Vec<(&FkTable, Kind)> = Vec::new();
    for t in &included {
        let forced = role_override(opts, &t.table);
        let junction = match forced {
            Some(TableRole::Edge) => {
                if t.foreign_keys.len() == 2 {
                    true
                } else {
                    draft.warnings.push(FkWarning::CannotBeEdge {
                        table: t.table.clone(),
                    });
                    false
                }
            }
            Some(TableRole::Vertex) => false,
            _ => opts.detect_junctions && looks_like_junction(t, &included),
        };
        if junction {
            kinds.push((t, Kind::Junction));
        } else if t.primary_key.is_empty() {
            draft.warnings.push(FkWarning::NoPrimaryKey {
                table: t.table.clone(),
            });
        } else {
            kinds.push((t, Kind::Vertex));
        }
    }

    // A junction whose ends are not both vertices cannot be an edge.
    let vertex_tables_now = |kinds: &Vec<(&FkTable, Kind)>| -> Vec<TableRef> {
        kinds
            .iter()
            .filter(|(_, k)| matches!(k, Kind::Vertex))
            .map(|(t, _)| t.table.clone())
            .collect()
    };
    let vertices = vertex_tables_now(&kinds);
    for entry in kinds.iter_mut() {
        if matches!(entry.1, Kind::Junction) {
            let ends_ok = entry
                .0
                .foreign_keys
                .iter()
                .all(|k| vertices.iter().any(|v| same_table(v, &k.references)));
            if !ends_ok {
                if entry.0.primary_key.is_empty() {
                    draft.warnings.push(FkWarning::NoPrimaryKey {
                        table: entry.0.table.clone(),
                    });
                    entry.1 = Kind::Vertex; // removed below
                } else {
                    draft.warnings.push(FkWarning::JunctionDemoted {
                        table: entry.0.table.clone(),
                    });
                    entry.1 = Kind::Vertex;
                }
            }
        }
    }
    kinds.retain(|(t, k)| !(matches!(k, Kind::Vertex) && t.primary_key.is_empty()));

    // Pass 2: vertex tables (aliases and labels unique).
    let mut aliases: Vec<String> = Vec::new();
    let mut vertex_labels: Vec<String> = Vec::new();
    let mut vertex_alias_of: Vec<(TableRef, String)> = Vec::new();
    for (t, k) in &kinds {
        if !matches!(k, Kind::Vertex) {
            continue;
        }
        let base_alias = if aliases.iter().any(|a| name_eq(a, &t.table.name)) {
            match &t.table.schema {
                Some(s) => format!("{s}_{}", t.table.name),
                None => t.table.name.clone(),
            }
        } else {
            t.table.name.clone()
        };
        let alias = unique_name(&aliases, &base_alias);
        aliases.push(alias.clone());
        let label = unique_label(
            &vertex_labels,
            &label_for_table(&t.table.name, opts.label_style),
        );
        vertex_labels.push(label.clone());
        graph.vertex_tables.push(VertexTable {
            alias: alias.clone(),
            table: t.table.clone(),
            key: t.primary_key.clone(),
            labels: vec![LabelDef {
                name: label,
                properties: t.columns.iter().map(|c| property(t, &c.name)).collect(),
            }],
        });
        vertex_alias_of.push((t.table.clone(), alias.clone()));
        draft.origins.push(ElementOrigin::Vertex {
            alias,
            table: t.table.clone(),
        });
    }
    let alias_for = |t: &TableRef| {
        vertex_alias_of
            .iter()
            .find(|(r, _)| same_table(r, t))
            .map(|(_, a)| a.clone())
    };

    // Pass 3: edges.
    // The vertex labels as the default style spells them, so a foreign-key
    // edge reads the same whichever label style the vertices use.
    let singular_vertex_labels: Vec<String> = kinds
        .iter()
        .filter(|(_, k)| matches!(k, Kind::Vertex))
        .map(|(t, _)| label_for_table(&t.table.name, LabelStyle::Singular))
        .collect();
    let mut edge_labels: Vec<String> = Vec::new();
    let new_edge_label = |base: String, edge_labels: &mut Vec<String>| {
        // Edge labels may repeat across edge tables (same name, no
        // properties) but must not collide with a vertex label.
        let collides = vertex_labels
            .iter()
            .chain(&singular_vertex_labels)
            .any(|v| name_eq(v, &base));
        let label = if collides {
            format!("Has{}", label_for_table(&base, LabelStyle::Singular))
        } else {
            base
        };
        if !edge_labels.iter().any(|l| name_eq(l, &label)) {
            edge_labels.push(label.clone());
        }
        label
    };
    for (t, k) in &kinds {
        match k {
            Kind::Junction => {
                let mut fks: Vec<&FkConstraint> = t.foreign_keys.iter().collect();
                fks.sort_by_key(|k| {
                    k.columns
                        .iter()
                        .map(|c| t.column_index(c))
                        .min()
                        .unwrap_or(usize::MAX)
                });
                let (src, dst) = (fks[0], fks[1]);
                let (Some(src_alias), Some(dst_alias)) =
                    (alias_for(&src.references), alias_for(&dst.references))
                else {
                    continue;
                };
                let fk_cols: Vec<String> =
                    fks.iter().flat_map(|k| k.columns.iter().cloned()).collect();
                let key = if t.primary_key.is_empty() {
                    draft.warnings.push(FkWarning::JunctionWithoutKey {
                        table: t.table.clone(),
                    });
                    fk_cols.clone()
                } else {
                    t.primary_key.clone()
                };
                let alias = unique_name(&aliases, &t.table.name);
                aliases.push(alias.clone());
                let label = new_edge_label(
                    label_for_table(&t.table.name, opts.label_style),
                    &mut edge_labels,
                );
                let properties = t
                    .columns
                    .iter()
                    .filter(|c| !column_in(&fk_cols, &c.name))
                    .map(|c| property(t, &c.name))
                    .collect();
                graph.edge_tables.push(EdgeTable {
                    alias: alias.clone(),
                    table: t.table.clone(),
                    key,
                    connections: vec![EdgeConnection {
                        source: EdgeEndpoint {
                            vertex: src_alias,
                            edge_columns: src.columns.clone(),
                            vertex_columns: src.referenced_columns.clone(),
                        },
                        destination: EdgeEndpoint {
                            vertex: dst_alias,
                            edge_columns: dst.columns.clone(),
                            vertex_columns: dst.referenced_columns.clone(),
                        },
                    }],
                    labels: vec![LabelDef {
                        name: label,
                        properties,
                    }],
                });
                draft.origins.push(ElementOrigin::JunctionEdge {
                    alias,
                    table: t.table.clone(),
                    source_constraint: src.name.clone(),
                    destination_constraint: dst.name.clone(),
                });
            }
            Kind::Vertex => {
                let Some(self_alias) = alias_for(&t.table) else {
                    continue;
                };
                for fk in &t.foreign_keys {
                    let Some(dst_alias) = alias_for(&fk.references) else {
                        draft.warnings.push(FkWarning::ReferencedTableNotVertex {
                            table: t.table.clone(),
                            constraint: fk.name.clone(),
                            references: fk.references.clone(),
                        });
                        continue;
                    };
                    let stem = match fk.columns.as_slice() {
                        [single] => column_stem(single),
                        _ => None,
                    };
                    // Named after the column, not a table, so the label style
                    // (which is about table names) does not apply: always
                    // PascalCase (`media_type_id` → `MediaType`).
                    let label_base = match &stem {
                        Some(s) => label_for_table(s, LabelStyle::Singular),
                        None => label_for_table(&fk.references.name, LabelStyle::Singular),
                    };
                    let label = new_edge_label(label_base, &mut edge_labels);
                    let alias_base = format!(
                        "{}_{}",
                        t.table.name,
                        stem.clone()
                            .unwrap_or_else(|| fk.references.name.clone())
                            .to_lowercase()
                    );
                    let alias = unique_name(&aliases, &alias_base);
                    aliases.push(alias.clone());
                    graph.edge_tables.push(EdgeTable {
                        alias: alias.clone(),
                        table: t.table.clone(),
                        key: t.primary_key.clone(),
                        connections: vec![EdgeConnection {
                            source: EdgeEndpoint {
                                vertex: self_alias.clone(),
                                edge_columns: t.primary_key.clone(),
                                vertex_columns: t.primary_key.clone(),
                            },
                            destination: EdgeEndpoint {
                                vertex: dst_alias,
                                edge_columns: fk.columns.clone(),
                                vertex_columns: fk.referenced_columns.clone(),
                            },
                        }],
                        labels: vec![LabelDef {
                            name: label,
                            properties: Vec::new(),
                        }],
                    });
                    draft.origins.push(ElementOrigin::ForeignKeyEdge {
                        alias,
                        table: t.table.clone(),
                        constraint: fk.name.clone(),
                    });
                }
            }
        }
    }
    draft.graph = graph;
    draft
}

// ---- scripts -----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptOptions {
    /// SQL Server: the schema the new node/edge tables are created in.
    pub sqlserver_schema: String,
    /// Copy the existing rows into the new graph (SQL Server, AGE).
    pub copy_data: bool,
}

impl Default for ScriptOptions {
    fn default() -> Self {
        Self {
            sqlserver_schema: "graph".to_string(),
            copy_data: true,
        }
    }
}

const DRAFT_HEADER: &str = "-- Draft property graph. Review it before you run it.";

/// Whether [`draft_script`] can produce a script for this target.
pub fn script_supported(target: GraphTarget) -> bool {
    matches!(
        target,
        GraphTarget::Native(
            GraphDialect::PgPgq
                | GraphDialect::OraclePgq
                | GraphDialect::DuckPgq
                | GraphDialect::SqlServer
                | GraphDialect::PgAge
        )
    )
}

/// The reviewable script that creates `graph` on `target`.
pub fn draft_script(
    target: GraphTarget,
    graph: &PropertyGraph,
    opts: &ScriptOptions,
) -> Result<String, GraphGenError> {
    let body = match target {
        GraphTarget::Native(GraphDialect::SqlServer) => sqlserver_script(graph, opts)?,
        GraphTarget::Native(GraphDialect::PgAge) => age_script(graph, opts)?,
        GraphTarget::Native(d) if d.is_sql_pgq() => {
            let engine = graph_engine(target);
            let renamed;
            let graph = if renames_clashing_properties(d) {
                renamed = rename_clashing_properties(graph, |s| engine.quote_ident(s));
                &renamed
            } else {
                graph
            };
            let mut ddl = engine.create_graph_ddl(graph)?;
            if !ddl.trim_end().ends_with(';') {
                ddl.push(';');
            }
            ddl
        }
        _ => return Err(GraphGenError::Unsupported),
    };
    Ok(format!("{DRAFT_HEADER}\n{body}\n"))
}

/// SQL/PGQ engines whose drafts get [`rename_clashing_properties`]: they
/// accept `column AS name` in `PROPERTIES`. DuckPGQ takes plain columns
/// only, so its draft keeps the column names.
pub fn renames_clashing_properties(d: GraphDialect) -> bool {
    matches!(d, GraphDialect::PgPgq | GraphDialect::OraclePgq)
}

/// Whether two engine type spellings name the same type (case, spaces).
pub fn same_sql_type(a: &str, b: &str) -> bool {
    let norm = |t: &str| -> String {
        t.split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .replace(", ", ",")
            .replace(" (", "(")
            .to_lowercase()
    };
    norm(a) == norm(b)
}

/// SQL/PGQ gives a property name one type across the whole graph
/// (PostgreSQL 19 refuses `property "name" data type mismatch: character
/// varying(120) vs. character varying(200)`). For every name whose declared
/// types differ, the type most element tables share keeps the name (ties: the
/// first one seen) and the other tables expose the column under
/// `<alias>_<name>` (`first_name AS employee_first_name`), unique in the
/// graph. `quote` quotes the column for the target. Properties without a
/// known type are left alone.
pub fn rename_clashing_properties(
    graph: &PropertyGraph,
    quote: impl Fn(&str) -> String,
) -> PropertyGraph {
    // (property name, [(type, [element aliases])]) in first-seen order.
    type Groups = Vec<(String, Vec<(String, Vec<String>)>)>;
    let mut groups: Groups = Vec::new();
    let elements = graph
        .vertex_tables
        .iter()
        .map(|v| (&v.alias, &v.labels))
        .chain(graph.edge_tables.iter().map(|e| (&e.alias, &e.labels)));
    for (alias, labels) in elements.clone() {
        for p in labels.iter().flat_map(|l| &l.properties) {
            let Some(ty) = p.data_type.as_deref() else {
                continue;
            };
            let gi = match groups.iter().position(|(n, _)| name_eq(n, &p.name)) {
                Some(i) => i,
                None => {
                    groups.push((p.name.clone(), Vec::new()));
                    groups.len() - 1
                }
            };
            let types = &mut groups[gi].1;
            let ti = match types.iter().position(|(t, _)| same_sql_type(t, ty)) {
                Some(i) => i,
                None => {
                    types.push((ty.to_string(), Vec::new()));
                    types.len() - 1
                }
            };
            if !types[ti].1.iter().any(|a| name_eq(a, alias)) {
                types[ti].1.push(alias.clone());
            }
        }
    }
    // (element alias, property name) → new name.
    let mut taken: Vec<String> = elements
        .flat_map(|(_, labels)| labels.iter().flat_map(|l| &l.properties))
        .map(|p| p.name.clone())
        .collect();
    let mut renames: Vec<(String, String, String)> = Vec::new();
    for (name, types) in &groups {
        if types.len() < 2 {
            continue;
        }
        let mut keep = 0;
        for (i, (_, aliases)) in types.iter().enumerate() {
            if aliases.len() > types[keep].1.len() {
                keep = i;
            }
        }
        for (i, (_, aliases)) in types.iter().enumerate() {
            if i == keep {
                continue;
            }
            for alias in aliases {
                let new_name = unique_name(&taken, &format!("{alias}_{name}"));
                taken.push(new_name.clone());
                renames.push((alias.clone(), name.clone(), new_name));
            }
        }
    }
    let mut g = graph.clone();
    if renames.is_empty() {
        return g;
    }
    let apply = |alias: &str, labels: &mut [LabelDef]| {
        for p in labels.iter_mut().flat_map(|l| l.properties.iter_mut()) {
            if p.data_type.is_none() {
                continue;
            }
            if let Some((_, _, new_name)) = renames
                .iter()
                .find(|(a, n, _)| name_eq(a, alias) && name_eq(n, &p.name))
            {
                if p.expression.is_none() {
                    p.expression = Some(quote(&p.name));
                }
                p.name = new_name.clone();
            }
        }
    };
    for v in &mut g.vertex_tables {
        apply(&v.alias, &mut v.labels);
    }
    for e in &mut g.edge_tables {
        apply(&e.alias, &mut e.labels);
    }
    g
}

/// Fill in a length/precision where SQL Server would otherwise pick a tiny
/// default (`nvarchar` alone is `nvarchar(1)`).
pub fn sqlserver_column_type(data_type: Option<&str>) -> String {
    let Some(t) = data_type.map(str::trim).filter(|t| !t.is_empty()) else {
        return "nvarchar(4000)".to_string();
    };
    if t.contains('(') {
        return t.to_string();
    }
    match t.to_ascii_lowercase().as_str() {
        "varchar" | "nvarchar" | "varbinary" => format!("{t}(max)"),
        "char" => "varchar(max)".to_string(),
        "nchar" => "nvarchar(max)".to_string(),
        "binary" => "varbinary(max)".to_string(),
        "decimal" | "numeric" => format!("{t}(38, 6)"),
        "timestamp" | "rowversion" => "varbinary(8)".to_string(),
        "text" => "nvarchar(max)".to_string(),
        "ntext" => "nvarchar(max)".to_string(),
        "image" => "varbinary(max)".to_string(),
        _ => t.to_string(),
    }
}

/// [`sqlserver_column_type`] for a primary-key column. An index key cannot
/// be a `(max)` type (Msg 1919), so an unsized string or binary key gets the
/// widest length that fits SQL Server's 900-byte clustered key instead.
pub fn sqlserver_key_column_type(data_type: Option<&str>) -> String {
    let t = sqlserver_column_type(data_type);
    let lower = t.to_ascii_lowercase().replace(' ', "");
    match lower.as_str() {
        "nvarchar(max)" => "nvarchar(450)".to_string(),
        "varchar(max)" => "varchar(900)".to_string(),
        "varbinary(max)" => "varbinary(900)".to_string(),
        _ => t,
    }
}

fn sqlserver_script(graph: &PropertyGraph, opts: &ScriptOptions) -> Result<String, GraphGenError> {
    if let Some(issue) = graph.validate().first() {
        return Err(GraphGenError::InvalidModel(format!("{issue:?}")));
    }
    let d = Some(Dialect::SqlServer);
    let q = |s: &str| quote_ident(d, s);
    let schema = opts.sqlserver_schema.trim();
    let target_table = |alias: &str| {
        if schema.is_empty() {
            TableRef::new(None, alias)
        } else {
            TableRef::new(Some(schema), alias)
        }
    };
    // The graph the engine renders: new tables named after the aliases,
    // typed columns, edges identified by $edge_id (no key columns).
    let mut g = graph.clone();
    for v in &mut g.vertex_tables {
        v.table = target_table(&v.alias);
        let key = v.key.clone();
        for l in &mut v.labels {
            for p in &mut l.properties {
                p.data_type = Some(if column_in(&key, &p.name) {
                    sqlserver_key_column_type(p.data_type.as_deref())
                } else {
                    sqlserver_column_type(p.data_type.as_deref())
                });
            }
        }
    }
    for e in &mut g.edge_tables {
        e.table = target_table(&e.alias);
        e.key.clear();
        for l in &mut e.labels {
            l.properties.retain(|p| p.expression.is_none());
            for p in &mut l.properties {
                p.data_type = Some(sqlserver_column_type(p.data_type.as_deref()));
            }
        }
    }
    let engine = graph_engine(GraphTarget::Native(GraphDialect::SqlServer));
    let mut out = Vec::new();
    if !schema.is_empty() {
        out.push(format!(
            "IF SCHEMA_ID(N'{}') IS NULL EXEC(N'CREATE SCHEMA {}');",
            schema.replace('\'', "''"),
            q(schema).replace('\'', "''")
        ));
    }
    out.push(engine.create_graph_ddl(&g)?);
    if opts.copy_data {
        let props = |labels: &[LabelDef]| -> Vec<String> {
            let mut names: Vec<String> = Vec::new();
            for p in labels.iter().flat_map(|l| &l.properties) {
                if p.expression.is_none() && !names.iter().any(|n| name_eq(n, &p.name)) {
                    names.push(p.name.clone());
                }
            }
            names
        };
        for (src, dst) in graph.vertex_tables.iter().zip(&g.vertex_tables) {
            let mut cols = props(&src.labels);
            for k in &src.key {
                if !column_in(&cols, k) {
                    cols.push(k.clone());
                }
            }
            let list = cols.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
            out.push(format!(
                "INSERT INTO {} ({list}) SELECT {list} FROM {};",
                engine.table_name(&dst.table),
                engine.table_name(&src.table)
            ));
        }
        for (src, dst) in graph.edge_tables.iter().zip(&g.edge_tables) {
            let cols = props(&dst.labels);
            for c in &src.connections {
                let (Some(sv), Some(dv)) =
                    (g.vertex(&c.source.vertex), g.vertex(&c.destination.vertex))
                else {
                    continue;
                };
                let on = |alias: &str, v: &VertexTable, end: &EdgeEndpoint| {
                    let vcols = if end.vertex_columns.is_empty() {
                        &v.key
                    } else {
                        &end.vertex_columns
                    };
                    end.edge_columns
                        .iter()
                        .zip(vcols)
                        .map(|(ec, vc)| format!("{alias}.{} = e.{}", q(vc), q(ec)))
                        .collect::<Vec<_>>()
                        .join(" AND ")
                };
                let mut insert_cols = vec!["$from_id".to_string(), "$to_id".to_string()];
                insert_cols.extend(cols.iter().map(|c| q(c)));
                let mut select = vec!["s.$node_id".to_string(), "d.$node_id".to_string()];
                select.extend(cols.iter().map(|c| format!("e.{}", q(c))));
                out.push(format!(
                    "INSERT INTO {} ({}) SELECT {} FROM {} AS e JOIN {} AS s ON {} JOIN {} AS d ON {};",
                    engine.table_name(&dst.table),
                    insert_cols.join(", "),
                    select.join(", "),
                    engine.table_name(&src.table),
                    engine.table_name(&sv.table),
                    on("s", sv, &c.source),
                    engine.table_name(&dv.table),
                    on("d", dv, &c.destination),
                ));
            }
        }
    }
    Ok(out.join("\n"))
}

fn age_script(graph: &PropertyGraph, opts: &ScriptOptions) -> Result<String, GraphGenError> {
    if let Some(issue) = graph.validate().first() {
        return Err(GraphGenError::InvalidModel(format!("{issue:?}")));
    }
    let engine = graph_engine(GraphTarget::Native(GraphDialect::PgAge));
    let mut out = vec![
        "LOAD 'age';".to_string(),
        "SET search_path = ag_catalog, \"$user\", public;".to_string(),
    ];
    // Several edge tables may share a label; AGE creates each label once.
    for line in engine.create_graph_ddl(graph)?.lines() {
        if !out.iter().any(|o| o == line) {
            out.push(line.to_string());
        }
    }
    if !opts.copy_data {
        return Ok(out.join("\n"));
    }
    let pg = Some(Dialect::Postgres);
    let q = |s: &str| quote_ident(pg, s);
    // AGE label tables live in the schema named after the graph and keep
    // the label's exact spelling, so they are always quoted.
    let label_table = |label: &str| {
        format!(
            "\"{}\".\"{}\"",
            graph.name.replace('"', "\"\""),
            label.replace('"', "\"\"")
        )
    };
    let lit = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let build_map = |alias: &str, cols: &[String]| {
        if cols.is_empty() {
            return "ag_catalog.agtype_build_map()".to_string();
        }
        let args: Vec<String> = cols
            .iter()
            .map(|c| format!("{}, {alias}.{}", lit(c), q(c)))
            .collect();
        format!("ag_catalog.agtype_build_map({})", args.join(", "))
    };
    let table_name = |t: &TableRef| match &t.schema {
        Some(s) => format!("{}.{}", q(s), q(&t.name)),
        None => q(&t.name),
    };
    let props = |labels: &[LabelDef]| -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for p in labels.iter().flat_map(|l| &l.properties) {
            if p.expression.is_none() && !names.iter().any(|n| name_eq(n, &p.name)) {
                names.push(p.name.clone());
            }
        }
        names
    };
    for v in &graph.vertex_tables {
        let Some(label) = v.labels.first() else {
            continue;
        };
        let mut cols = props(&v.labels);
        for k in &v.key {
            if !column_in(&cols, k) {
                cols.push(k.clone());
            }
        }
        out.push(format!(
            "INSERT INTO {} (properties) SELECT {} FROM {} AS t;",
            label_table(&label.name),
            build_map("t", &cols),
            table_name(&v.table)
        ));
    }
    for e in &graph.edge_tables {
        let Some(label) = e.labels.first() else {
            continue;
        };
        let cols = props(&e.labels);
        for c in &e.connections {
            let (Some(sv), Some(dv)) = (
                graph.vertex(&c.source.vertex),
                graph.vertex(&c.destination.vertex),
            ) else {
                continue;
            };
            let (Some(sl), Some(dl)) = (sv.labels.first(), dv.labels.first()) else {
                continue;
            };
            // Match each end on its key properties: the vertex's properties
            // contain {key: value} built from the edge row's columns.
            let contains = |alias: &str, v: &VertexTable, end: &EdgeEndpoint| {
                let vcols = if end.vertex_columns.is_empty() {
                    &v.key
                } else {
                    &end.vertex_columns
                };
                let args: Vec<String> = vcols
                    .iter()
                    .zip(&end.edge_columns)
                    .map(|(vc, ec)| format!("{}, e.{}", lit(vc), q(ec)))
                    .collect();
                format!(
                    "{alias}.properties @> ag_catalog.agtype_build_map({})",
                    args.join(", ")
                )
            };
            out.push(format!(
                "INSERT INTO {} (start_id, end_id, properties) SELECT s.id, d.id, {} FROM {} AS e JOIN {} AS s ON {} JOIN {} AS d ON {};",
                label_table(&label.name),
                build_map("e", &cols),
                table_name(&e.table),
                label_table(&sl.name),
                contains("s", sv, &c.source),
                label_table(&dl.name),
                contains("d", dv, &c.destination),
            ));
        }
    }
    Ok(out.join("\n"))
}

#[cfg(test)]
#[path = "fk_generate_tests.rs"]
mod tests;
