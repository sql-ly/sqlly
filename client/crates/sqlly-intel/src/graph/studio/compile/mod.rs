//! IR → executable query, per target (spec §9).
//!
//! [`compile`] returns the statement text, its parameters, and the
//! [`RowMapping`] that reads the rows back as graph elements. One IR value
//! always compiles to one [`CompiledQuery`] list; the UI previews exactly
//! what it will run (G34).
//!
//! Routing (hybrid mode, §5.4): each hop is compiled by the adapter its
//! edge type belongs to. A pattern that mixes native and relational hops in
//! one statement is only emitted where the engine can express it (SQL Server
//! `MATCH` plus ordinary joins in the same `FROM`; SQL/PGQ `GRAPH_TABLE`
//! joined to base tables); otherwise compilation fails with
//! [`CompileError::MixedPattern`] and an actionable message instead of
//! pretending.

mod cypher;
pub mod flavor;
mod pgq;
mod plan;
mod route;
pub mod rows;
mod sql;
#[cfg(test)]
mod tests;

pub use flavor::{Flavor, render_key_literal, render_literal};
pub use rows::{PathElement, split_path_elements};

use super::identity::{KeyValue, SourceScope};
use super::ir::StudioQuery;
use super::schema::{StudioSchema, TypeId};
use super::target::StudioTarget;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error, Serialize, Deserialize)]
pub enum CompileError {
    #[error("unknown node type `{0}`")]
    UnknownNodeType(String),
    #[error("unknown edge type `{0}`")]
    UnknownEdgeType(String),
    #[error("`{property}` is not a property of `{type_id}`")]
    UnknownProperty { type_id: String, property: String },
    #[error("`{edge}` cannot connect `{from}` to `{to}`")]
    InvalidEndpoints {
        edge: String,
        from: String,
        to: String,
    },
    #[error("the key has {got} values but `{type_id}` has {expected} key columns")]
    KeyArity {
        type_id: String,
        expected: usize,
        got: usize,
    },
    #[error("`{0}` has no stable key, so it cannot be looked up or expanded")]
    NoStableKey(String),
    #[error(
        "this pattern mixes native graph and relational hops in a way {0} cannot run as one query"
    )]
    MixedPattern(String),
    #[error("{0} is not supported on this server: {1}")]
    Unsupported(String, String),
    #[error("paths longer than {0} hops are not searched")]
    TooDeep(u32),
    #[error("{0}")]
    Invalid(String),
}

/// One parameter of a compiled statement.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryParam {
    /// Placeholder name as it appears in `sql` (`@p1`, `$1`, `:p1`, `?`),
    /// or the literal's position when rendered inline.
    pub name: String,
    pub value: Value,
    /// SQL type the value is bound/cast as (`int`, `nvarchar(4000)`).
    pub sql_type: String,
}

/// How the parameters are carried in `sql`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ParamStyle {
    /// Placeholders; the executor binds `params`.
    Bound,
    /// Escaped literals already in `sql`; `params` lists them for the
    /// Parameters panel only. Used where the query service cannot bind.
    Inline,
}

/// How to read one node out of each row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeColumns {
    /// Pattern alias (or `"n"` / `"nbr"` for search/expand).
    pub alias: String,
    /// Fixed type, or `None` when `type_column` says it per row.
    pub type_id: Option<TypeId>,
    /// Column holding the type id text (union queries over several types).
    pub type_column: Option<String>,
    /// Result columns holding the key, in key order.
    pub key_columns: Vec<String>,
    /// The key values are engine-opaque ids (`$node_id`, graphid).
    pub opaque_key: bool,
    pub caption_column: Option<String>,
    /// (property name, result column).
    pub properties: Vec<(String, String)>,
}

/// How to read one edge out of each row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgeColumns {
    pub alias: String,
    pub type_id: Option<TypeId>,
    pub type_column: Option<String>,
    /// Aliases of the [`NodeColumns`] at each end, in stored direction.
    pub source_alias: String,
    pub target_alias: String,
    /// Edge key columns (native edge id, junction row key). Empty for a
    /// plain FK edge, whose identity is its endpoints.
    pub key_columns: Vec<String>,
    pub opaque_key: bool,
    pub properties: Vec<(String, String)>,
    /// The edge is a virtual FK/junction/join edge (identity kind).
    pub is_virtual: bool,
}

/// Rows → graph elements, produced together with the SQL.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct RowMapping {
    pub nodes: Vec<NodeColumns>,
    pub edges: Vec<EdgeColumns>,
    /// Column holding an ordered path (JSON array of node/edge identities)
    /// when the engine returns whole paths.
    pub path_column: Option<String>,
    /// Columns holding a path's node keys / edge keys in order (SQL Server
    /// `STRING_AGG ... WITHIN GROUP (GRAPH PATH)` over the key, recursive CTE
    /// path accumulators). Separator-delimited, each component escaped.
    pub path_node_keys_column: Option<String>,
    pub path_edge_keys_column: Option<String>,
    /// Count queries: (edge type column, count column).
    pub count_columns: Option<(String, String)>,
    /// Rows kept per [`RowMapping::limit_partition`] group (or overall);
    /// a row beyond it is the probe row: it is dropped and the delta is
    /// marked truncated. Added by S1.
    #[serde(default)]
    pub row_limit: Option<u32>,
    /// Node alias whose identity partitions [`RowMapping::row_limit`] (the
    /// expanded node, so the limit is per node).
    #[serde(default)]
    pub limit_partition: Option<String>,
    /// Cells are JSON text to parse first (Apache AGE `agtype`).
    #[serde(default)]
    pub json_cells: bool,
    /// Cypher paths: JSON lists of node labels, relationship types, and
    /// each relationship's start-node id, aligned with the id lists in
    /// [`RowMapping::path_node_keys_column`] / `path_edge_keys_column`.
    #[serde(default)]
    pub path_node_types_column: Option<String>,
    #[serde(default)]
    pub path_edge_types_column: Option<String>,
    #[serde(default)]
    pub path_edge_sources_column: Option<String>,
}

/// One statement to run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledQuery {
    /// The statement exactly as it will be sent.
    pub sql: String,
    pub params: Vec<QueryParam>,
    pub param_style: ParamStyle,
    pub mapping: RowMapping,
    /// One more row than the limit is requested; seeing it means
    /// "truncated" (spec §8: limits and omitted neighbours are marked).
    pub probe_limit: Option<u32>,
    /// Caveats shown under the SQL preview ("SHORTEST_PATH returns one path
    /// per pair when several are tied", "LIKE '%x%' scans the table").
    pub notes: Vec<String>,
}

/// Compile one request. `scope` is stamped on every identity the mapping
/// produces.
pub fn compile(
    query: &StudioQuery,
    schema: &StudioSchema,
    target: &StudioTarget,
) -> Result<Vec<CompiledQuery>, CompileError> {
    route::compile(query, schema, target)
}

/// Rows → elements: implemented next to the compiler so mapping and SQL
/// cannot disagree. `rows` are JSON cell values (see
/// `graph::result::cell_to_value`), one Vec per row, in `columns` order.
pub fn apply_mapping(
    mapping: &RowMapping,
    scope: &SourceScope,
    columns: &[String],
    rows: &[Vec<Value>],
) -> super::scene::GraphDelta {
    rows::apply_mapping(mapping, scope, columns, rows)
}

/// Parse a key list from a path accumulator column (the format is in
/// [`rows`]: `type=tag:value|tag:value;…`, components percent-escaped).
pub fn split_path_keys(text: &str) -> Vec<Vec<KeyValue>> {
    rows::split_path_elements(text)
        .into_iter()
        .map(|e| e.key)
        .collect()
}
