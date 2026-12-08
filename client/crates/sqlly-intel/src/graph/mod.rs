//! Property graphs, one layer above the language model in
//! `sqlly_lang::graph`: everything that reasons about a graph *on an
//! engine* — SQL generation, catalog loading, result extraction — plus one
//! module per parallel feature slice (see `docs/graph/ownership.md`).
//!
//! Contracts:
//! - [`GraphSqlGen`] — DDL, next-hop expand, stats, index advice; defaults
//!   are ISO SQL/PGQ + relational SQL over the underlying tables.
//! - [`GraphCatalog`] — which catalog queries to run and how to parse them
//!   into `PropertyGraph`s (pure: the caller executes).
//! - [`graph_engine`] — the registration slot from [`GraphTarget`] to the
//!   engine's implementation in [`engines`].
//! - [`result`] — result rows → [`GraphResult`] (nodes, edges, paths) via
//!   [`ResultBindings`].
//!
//! All pure and wasm-safe.

pub mod catalog;
pub mod ddl;
pub mod diagnostics;
pub mod engines;
pub mod fk_generate;
pub mod format;
pub mod index_advisor;
pub mod intellisense;
pub mod lint;
pub mod plan_annotations;
pub mod registry;
pub mod result;
pub mod sites;
pub mod snippets;
pub mod sqlgen;
pub mod stats;
pub mod studio;
pub mod target;
pub mod translate;
pub mod view;

pub use catalog::{CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError};
pub use registry::{GraphEngine, graph_engine};
pub use result::{
    ElementBinding, ElementKind, GraphEdge, GraphNode, GraphPath, GraphResult, IdSource,
    LabelSource, ResultBindings, extract_graph, infer_bindings,
};
pub use sqlgen::{
    ExistingIndex, ExpandDirection, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen,
    IndexAdvice, IndexReason, StatsKind, StatsQuery,
};
pub use target::GraphTarget;

#[cfg(test)]
mod sqlgen_tests;
