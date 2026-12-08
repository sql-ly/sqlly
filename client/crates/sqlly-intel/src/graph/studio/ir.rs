//! The Studio query IR (spec §9 "Compiler design").
//!
//! Every database request the Studio makes is one of these values. The
//! compiler emits SQL *and* the row → graph mapping from the same value, so
//! the preview and the executed query can never drift apart (G34). Values
//! are carried as typed [`KeyValue`]s / JSON and become bound parameters or
//! escaped literals at compile time; free text is never spliced into SQL
//! (G17). Identifiers are checked against the [`super::StudioSchema`] before
//! they are quoted (G16).

use super::identity::{KeyValue, NodeIdentity};
use super::schema::TypeId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Default neighbours fetched per expand action (spec §8).
pub const DEFAULT_EXPAND_LIMIT: u32 = 50;
/// Default rows for a search.
pub const DEFAULT_SEARCH_LIMIT: u32 = 25;
/// Default initial scene cap.
pub const DEFAULT_INITIAL_NODES: u32 = 100;
/// Hard caps (configurable in preferences; these are the shipped defaults).
pub const DEFAULT_SCENE_NODE_CAP: usize = 5_000;
pub const DEFAULT_SCENE_EDGE_CAP: usize = 15_000;
/// Soft warning thresholds.
pub const SOFT_WARN_NODES: usize = 1_000;
pub const SOFT_WARN_EDGES: usize = 3_000;
/// Deepest path search the Studio will issue.
pub const MAX_PATH_HOPS: u32 = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Direction {
    Outgoing,
    Incoming,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    /// Case-insensitive prefix match (`LIKE 'x%'` with escaping).
    StartsWith,
    /// Case-insensitive substring (`LIKE '%x%'`): a broad scan; the UI
    /// warns before running it on an unindexed column.
    Contains,
    IsNull,
    IsNotNull,
}

/// A property filter. `alias` names the pattern element (or is empty for
/// the single subject of a search/expand).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Predicate {
    Compare {
        alias: String,
        property: String,
        op: CompareOp,
        /// Ignored for `IsNull` / `IsNotNull`.
        value: Value,
    },
    And(Vec<Predicate>),
    Or(Vec<Predicate>),
    Not(Box<Predicate>),
}

impl Predicate {
    pub fn eq(alias: &str, property: &str, value: Value) -> Self {
        Predicate::Compare {
            alias: alias.into(),
            property: property.into(),
            op: CompareOp::Eq,
            value,
        }
    }

    /// Every (alias, property) the predicate reads, for validation.
    pub fn properties(&self) -> Vec<(&str, &str)> {
        match self {
            Predicate::Compare {
                alias, property, ..
            } => vec![(alias.as_str(), property.as_str())],
            Predicate::And(ps) | Predicate::Or(ps) => {
                ps.iter().flat_map(Predicate::properties).collect()
            }
            Predicate::Not(p) => p.properties(),
        }
    }
}

/// Row bounds for one request. Ordering is always deterministic (keys), so
/// pages are stable (spec §8).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Max rows (neighbours per node for expand).
    pub rows: u32,
    /// Skip this many rows (pagination).
    pub offset: u32,
    /// Server-side timeout, seconds (connection policy may lower it).
    pub timeout_secs: u32,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rows: DEFAULT_EXPAND_LIMIT,
            offset: 0,
            timeout_secs: 30,
        }
    }
}

/// Find entities of one type (spec §7).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SearchSpec {
    pub node_type: TypeId,
    /// Exact key lookup (all key columns, in order). When set, `filter` is
    /// ANDed.
    pub key: Option<Vec<KeyValue>>,
    /// Property filter; aliases are empty.
    pub filter: Option<Predicate>,
    pub limits: Limits,
}

/// Neighbours of nodes already on the canvas (spec §8).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExpandSpec {
    pub from: Vec<NodeIdentity>,
    pub direction: Direction,
    /// Restrict to these edge types (empty = all allowed by the perspective).
    pub edge_types: Vec<TypeId>,
    /// Restrict to these neighbour node types (empty = any).
    pub target_types: Vec<TypeId>,
    /// Database filter on the neighbour (alias empty).
    pub filter: Option<Predicate>,
    /// `rows` is the per-node neighbour limit.
    pub limits: Limits,
}

/// Paths between two nodes (spec §10).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PathSpec {
    pub from: NodeIdentity,
    pub to: NodeIdentity,
    pub edge_types: Vec<TypeId>,
    pub direction: Direction,
    pub min_hops: u32,
    /// Capped at [`MAX_PATH_HOPS`].
    pub max_hops: u32,
    /// Shortest only (one path, ties broken by the engine) vs. all simple
    /// paths up to `max_hops` (bounded by `limits.rows`).
    pub shortest: bool,
    pub limits: Limits,
}

/// A node in a visual pattern (spec §9).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatternNode {
    pub alias: String,
    pub node_type: TypeId,
    /// Pin this element to one known node.
    pub identity: Option<NodeIdentity>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatternEdge {
    pub alias: String,
    pub edge_type: TypeId,
    /// Aliases of the pattern nodes, in the edge's stored direction when
    /// `direction` is `Outgoing`.
    pub from: String,
    pub to: String,
    pub direction: Direction,
}

/// What a pattern query returns.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Projection {
    /// Every element's identity + caption + light properties (graph view).
    Elements,
    /// Chosen (alias, property) columns for the grid, plus identities so the
    /// rows can still be drawn.
    Properties(Vec<(String, String)>),
}

/// A fixed-length pattern (MVP), e.g. `(c:Customer)-[p:PLACED]->(o:Order)`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PatternSpec {
    pub nodes: Vec<PatternNode>,
    pub edges: Vec<PatternEdge>,
    pub filter: Option<Predicate>,
    pub projection: Projection,
    pub limits: Limits,
}

/// Fetch the full properties of nodes (inspector, wide values).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FetchSpec {
    pub nodes: Vec<NodeIdentity>,
    /// Include wide columns (text/blob/json).
    pub wide: bool,
}

/// One Studio request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum StudioQuery {
    Search(SearchSpec),
    Expand(ExpandSpec),
    Path(PathSpec),
    Pattern(PatternSpec),
    Fetch(FetchSpec),
    /// Neighbour counts per edge type for one node (on demand only, §8).
    CountNeighbors {
        node: NodeIdentity,
        direction: Direction,
    },
}
