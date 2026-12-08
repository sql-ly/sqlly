//! DuckPGQ's own graph statistics (feature 20 on DuckDB).
//!
//! The relational defaults in [`crate::graph::sqlgen`] already count
//! vertices, edges, degrees, hubs and orphans over the underlying tables and
//! work without the extension. With DuckPGQ loaded, two table functions add
//! what plain SQL can't cheaply give:
//!
//! - `summarize_property_graph(g)`: one row per element table with vertex
//!   or edge counts, distinct sources/destinations, isolated vertices and
//!   in/out-degree min/avg/max and quartiles;
//! - `pagerank(g, VertexLabel, EdgeLabel)`: the influential vertices, a
//!   better "hub" list than raw out-degree.

use super::quote_ident;
use crate::graph::catalog::{CatalogQuery, CatalogResult};
use serde::{Deserialize, Serialize};
use sqlly_lang::graph::PropertyGraph;

pub const SUMMARY_ID: &str = "duckpgq.summary";

pub fn summary_query(g: &PropertyGraph) -> CatalogQuery {
    CatalogQuery::new(
        SUMMARY_ID,
        format!("FROM summarize_property_graph({})", graph_arg(g)),
    )
}

/// DuckPGQ table functions take the graph name as a bare identifier.
fn graph_arg(g: &PropertyGraph) -> String {
    quote_ident(&g.name)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct DegreeSummary {
    pub min: Option<f64>,
    pub avg: Option<f64>,
    pub max: Option<f64>,
    pub q25: Option<f64>,
    pub q50: Option<f64>,
    pub q75: Option<f64>,
}

/// One row of `summarize_property_graph`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementSummary {
    pub table: String,
    pub is_vertex_table: bool,
    pub source_table: Option<String>,
    pub destination_table: Option<String>,
    pub vertex_count: Option<i64>,
    pub edge_count: Option<i64>,
    pub unique_sources: Option<i64>,
    pub unique_destinations: Option<i64>,
    /// Source-table vertices with no outgoing edge in this edge table.
    pub isolated_sources: Option<i64>,
    /// Destination-table vertices with no incoming edge in this edge table.
    pub isolated_destinations: Option<i64>,
    pub in_degree: DegreeSummary,
    pub out_degree: DegreeSummary,
}

fn int(r: &CatalogResult<'_>, row: &[sqlly_core::event::CellValue], name: &str) -> Option<i64> {
    r.text(row, name).and_then(|t| {
        t.parse::<i64>()
            .ok()
            .or_else(|| t.parse::<f64>().ok().map(|f| f as i64))
    })
}

fn float(r: &CatalogResult<'_>, row: &[sqlly_core::event::CellValue], name: &str) -> Option<f64> {
    r.text(row, name).and_then(|t| t.parse().ok())
}

fn degrees(
    r: &CatalogResult<'_>,
    row: &[sqlly_core::event::CellValue],
    dir: &str,
) -> DegreeSummary {
    let f = |stat: &str| float(r, row, &format!("{stat}_{dir}_degree"));
    DegreeSummary {
        min: f("min"),
        avg: f("avg"),
        max: f("max"),
        q25: f("q25"),
        q50: f("q50"),
        q75: f("q75"),
    }
}

pub fn parse_summary(r: &CatalogResult<'_>) -> Vec<ElementSummary> {
    r.rows
        .iter()
        .filter_map(|row| {
            Some(ElementSummary {
                table: r.text(row, "table_name")?,
                is_vertex_table: r.flag(row, "is_vertex_table"),
                source_table: r.text(row, "source_table"),
                destination_table: r.text(row, "destination_table"),
                vertex_count: int(r, row, "vertex_count"),
                edge_count: int(r, row, "edge_count"),
                unique_sources: int(r, row, "unique_source_count"),
                unique_destinations: int(r, row, "unique_destination_count"),
                isolated_sources: int(r, row, "isolated_sources"),
                isolated_destinations: int(r, row, "isolated_destinations"),
                in_degree: degrees(r, row, "in"),
                out_degree: degrees(r, row, "out"),
            })
        })
        .collect()
}

pub const PAGERANK_ID: &str = "duckpgq.pagerank";

/// The `limit` highest-PageRank vertices of `vertex_label` over
/// `edge_label`. Rows: the vertex key column(s), then `pagerank`.
pub fn pagerank_query(
    g: &PropertyGraph,
    vertex_label: &str,
    edge_label: &str,
    limit: u32,
) -> CatalogQuery {
    CatalogQuery::new(
        PAGERANK_ID,
        format!(
            "SELECT * FROM pagerank({}, {}, {}) ORDER BY pagerank DESC LIMIT {}",
            graph_arg(g),
            quote_ident(vertex_label),
            quote_ident(edge_label),
            limit.max(1)
        ),
    )
}

/// `(key text, score)` pairs from a [`pagerank_query`] result.
pub fn parse_pagerank(r: &CatalogResult<'_>) -> Vec<(String, f64)> {
    let Some(score_col) = r.column("pagerank") else {
        return Vec::new();
    };
    r.rows
        .iter()
        .filter_map(|row| {
            let score: f64 = crate::graph::catalog::cell_text(row.get(score_col)?)?
                .parse()
                .ok()?;
            let key: Vec<String> = row
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != score_col)
                .filter_map(|(_, c)| crate::graph::catalog::cell_text(c))
                .collect();
            Some((key.join("|"), score))
        })
        .collect()
}

/// `SELECT … FROM weakly_connected_component(g, V, E)` grouped into
/// component sizes, largest first. Rows: `component`, `vertices`.
pub fn component_sizes_query(
    g: &PropertyGraph,
    vertex_label: &str,
    edge_label: &str,
) -> CatalogQuery {
    CatalogQuery::new(
        "duckpgq.components",
        format!(
            "SELECT componentId AS component, count(*) AS vertices FROM weakly_connected_component({}, {}, {}) GROUP BY componentId ORDER BY vertices DESC, component",
            graph_arg(g),
            quote_ident(vertex_label),
            quote_ident(edge_label)
        ),
    )
}
