//! DuckDB with the `duckpgq` community extension (feature 17, plus the
//! engine side of 1, 6, 10, 11, 12 and 20 on DuckDB).
//!
//! Facts this module is built on, checked against DuckDB 2.0.1 with duckpgq
//! `7e300af593` (2026-12-03):
//!
//! - Installing is `INSTALL duckpgq FROM community`; every session then needs
//!   `LOAD duckpgq`, and on DuckDB 2.0+ also
//!   `SET active_grammar_extensions = [..., 'duckpgq']`. Without the grammar
//!   switch, a loaded extension still answers `CREATE PROPERTY GRAPH` with
//!   `syntax error at or near "PROPERTY"`. See [`session`].
//! - Graph definitions are rows of the ordinary table `__duckpgq_internal`
//!   in the database file (one row per element table), so they survive a
//!   reopen and can be read without the extension loaded. See [`catalog`].
//! - The DDL is not ISO: there is no `KEY` clause, `PROPERTIES (…)` comes
//!   before `LABEL`, each element table has exactly one label (plus an
//!   optional integer discriminator), and `ALTER PROPERTY GRAPH` does not
//!   exist. See [`ddl`] and [`check`].
//! - `vertices(p)`, `edges(p)` and `element_id(p)` return *row ids* of the
//!   vertex and edge tables, not keys. See [`paths`].
//! - A variable-length path (`->{1,3}`, `->+`, `->*`) over a vertex table
//!   whose row ids have gaps (rows deleted from the middle) fails with
//!   `INTERNAL Error: Attempted to access index …` and invalidates the whole
//!   database instance. [`check::rowid_gap_queries`] lets the native layer
//!   refuse such a query before it runs.
//!
//! Everything here is pure: the native module
//! (`sqlly_engines::duckdb::graph`) runs the queries and hands rows back.

pub mod catalog;
pub mod check;
pub mod ddl;
pub mod paths;
pub mod session;
pub mod stats;

#[cfg(test)]
mod tests;

use crate::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError};
use crate::graph::sqlgen::{GraphGenError, GraphSqlGen};
use crate::graph::target::GraphTarget;
use sqlly_lang::graph::keywords::is_graph_keyword;
use sqlly_lang::graph::{GraphDialect, PropertyGraph};
use sqlly_lang::sqllex::dialect_tables::is_keyword;
use sqlly_lang::sqlmodel::Dialect;

pub struct DuckPgqGraph;

impl GraphCatalog for DuckPgqGraph {
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        vec![session::probe_query()]
    }

    /// Only valid when the probe reported `has_graph_catalog`: the queries
    /// read `__duckpgq_internal`, which DuckPGQ creates with the first graph.
    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        catalog::list_graphs_queries()
    }

    fn parse_graphs(
        &self,
        results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        catalog::parse_graphs(results)
    }
}

impl GraphSqlGen for DuckPgqGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::DuckPgq)
    }

    /// DuckDB folds nothing (identifiers are case-insensitive and keep their
    /// case), so only keywords and non-plain names are quoted. Graph DDL
    /// words (`label`, `edge`, `source`, …) are quoted too, because the
    /// DuckPGQ grammar reserves them inside `CREATE PROPERTY GRAPH`.
    fn quote_ident(&self, name: &str) -> String {
        quote_ident(name)
    }

    fn create_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        ddl::create_graph_ddl(self, g)
    }
}

/// DuckDB identifier quoting (see [`DuckPgqGraph::quote_ident`]).
pub fn quote_ident(name: &str) -> String {
    let plain = name
        .bytes()
        .next()
        .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
    if plain
        && !is_keyword(name, Dialect::Postgres)
        && !is_graph_keyword(name, GraphDialect::DuckPgq)
    {
        name.to_string()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

/// A SQL string literal.
pub(crate) fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}
