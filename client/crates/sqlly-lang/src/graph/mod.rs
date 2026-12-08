//! Property graphs: the shared, pure language layer every graph feature
//! builds on. See `docs/graph/ownership.md` for the feature numbers (1–20)
//! and which module each parallel slice owns.
//!
//! - [`dialect`] — [`GraphDialect`] (PostgreSQL SQL/PGQ, Apache AGE, SQL
//!   Server, Oracle SQL/PGQ, DuckPGQ, FalkorDB), [`GraphFeature`] and the
//!   per-engine capability resolution ([`resolve_graph_profile`]).
//! - [`model`] — the dialect-neutral [`PropertyGraph`] (vertex/edge tables,
//!   labels, properties, endpoint key mappings).
//! - [`pattern`] — the path-pattern AST, the SQL/PGQ + Cypher parser, the SQL
//!   Server `MATCH` front-end, and a renderer to any of the three syntaxes.
//! - [`keywords`] — graph keywords/functions per dialect (overlaid by the
//!   highlighter in graph contexts, never merged into the lexer tables).
//! - [`locate`] — find `GRAPH_TABLE(…)`, AGE `cypher(…)`, SQL Server
//!   `MATCH(…)` and FalkorDB `GRAPH.*` commands in editor text.
//!
//! Everything here is pure and builds for every target including wasm.
//! SQL generation, catalog loading contracts and result extraction live one
//! layer up in `sqlly_intel::graph`.

pub mod dialect;
pub mod keywords;
pub mod locate;
pub mod model;
pub mod pattern;

pub use dialect::{
    GraphDialect, GraphEngineProfile, GraphFeature, GraphFeatureSet, GraphProbe, PatternSyntax,
    cte_fallback_features, resolve_graph_profile,
};
pub use model::{
    EdgeConnection, EdgeEndpoint, EdgeTable, LabelDef, ModelIssue, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};
