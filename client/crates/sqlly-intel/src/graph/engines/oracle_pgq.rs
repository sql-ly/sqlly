//! Oracle Database 23ai/26ai SQL/PGQ (`CREATE PROPERTY GRAPH`,
//! `GRAPH_TABLE`). Verified against Oracle AI Database 26ai Free 23.26.4.
//!
//! - [`catalog`]: probe (version, `CREATE PROPERTY GRAPH` privilege) and the
//!   `ALL_PROPERTY_GRAPHS` / `ALL_PG_*` catalog (feature 6), existing
//!   indexes for the advisor (19).
//! - [`sqlgen`]: expand over computed properties (11), Oracle index advice
//!   (19). DDL, drop and stats use the SQL/PGQ and relational defaults,
//!   which run unchanged on Oracle (`FETCH FIRST n ROWS ONLY`, upper-case
//!   folding, `table AS alias` in graph DDL).
//! - [`compat`]: what Oracle's `GRAPH_TABLE` rejects that ISO SQL/PGQ
//!   allows (features 1 and 4), with the ORA- code each one raises.
//! - [`results`]: `VERTEX_ID`/`EDGE_ID` columns → graph results whose ids
//!   match the expand queries (10, 11).
//! - [`fk`]: draft a property graph from foreign keys (7).
//!
//! Syntax differences from PostgreSQL 19 SQL/PGQ that matter here: labels
//! only with `IS` (no `:`), bounded quantifiers only, no path search
//! prefixes or path modes, `COLUMNS` is mandatory, `ONE ROW PER VERTEX |
//! STEP` and `a.*` exist, identifiers fold to upper case, and the catalog
//! is the `ALL_PG_*` dictionary views rather than `pg_catalog` tables.

pub mod catalog;
pub mod compat;
pub mod fk;
pub mod results;
pub mod sqlgen;

#[cfg(test)]
mod tests;

use crate::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError};
use crate::graph::sqlgen::{
    ExistingIndex, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen, IndexAdvice,
};
use crate::graph::target::GraphTarget;
use sqlly_lang::graph::{GraphDialect, PropertyGraph};

pub use catalog::{OracleProbe, list_graphs_queries_for_owner, parse_probe};

pub struct OraclePgqGraph;

impl GraphCatalog for OraclePgqGraph {
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        vec![catalog::probe_query(), catalog::privileges_query()]
    }

    /// Graphs in the session's current schema; use
    /// [`list_graphs_queries_for_owner`] for another schema.
    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        catalog::list_graphs_queries_for_owner(None)
    }

    fn parse_graphs(
        &self,
        results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        catalog::parse_graphs(results)
    }
}

impl GraphSqlGen for OraclePgqGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::OraclePgq)
    }

    fn expand_queries(
        &self,
        g: &PropertyGraph,
        req: &ExpandRequest,
    ) -> Result<Vec<GeneratedQuery>, GraphGenError> {
        sqlgen::expand_queries(self, g, req)
    }

    fn index_advice(&self, g: &PropertyGraph, existing: &[ExistingIndex]) -> Vec<IndexAdvice> {
        sqlgen::index_advice(self, g, existing)
    }
}
