//! Native SQL Server graph support (feature 17 engine slice).
//!
//! The pure catalog/SQL contract lives in
//! `sqlly_intel::graph::engines::sqlserver`; this module runs it over a warm
//! [`TdsClient`]: the version probe, the implicit graph from `sys.tables` /
//! `sys.edge_constraints`, existing graph-table indexes, the relational
//! schema the foreign-key generator reads, the stats queries, and estimated
//! plans (for the plan hop annotations). Every query is read-only catalog
//! or `SELECT` text the pure layer generated; nothing here changes data.

use futures::TryStreamExt;
use sqlly_core::event::ResultColumn;
use sqlly_core::{MaterializedResultSet, StudioResult};
use sqlly_intel::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalog};
use sqlly_intel::graph::engines::sqlserver::SqlServerGraph;
use sqlly_intel::graph::engines::sqlserver::fk_graph::{
    RelTable, parse_relational_schema, relational_schema_queries,
};
use sqlly_intel::graph::engines::sqlserver::indexes::{
    existing_indexes_query, parse_existing_indexes,
};
use sqlly_intel::graph::sqlgen::{ExistingIndex, GraphSqlGen, StatsQuery};
use sqlly_lang::graph::{GraphEngineProfile, GraphProbe, PropertyGraph, resolve_graph_profile};
use sqlly_lang::sqlmodel::DatabaseType;
use tiberius::QueryItem;

use crate::tds::client::TdsClient;
use crate::tds::convert::{column_data_to_cell, column_type_to_sql_name};
use crate::tds::error::to_query_error;

/// Run one plain batch (no `sp_executesql` wrapper) and materialize every
/// result set. Catalog text only; never user input.
pub async fn simple_rows(
    client: &mut TdsClient,
    sql: &str,
) -> StudioResult<Vec<MaterializedResultSet>> {
    let mut stream = client.simple_query(sql).await.map_err(to_query_error)?;
    let mut sets: Vec<MaterializedResultSet> = Vec::new();
    while let Some(item) = stream.try_next().await.map_err(to_query_error)? {
        match item {
            QueryItem::Metadata(meta) => sets.push(MaterializedResultSet {
                columns: meta
                    .columns()
                    .iter()
                    .map(|c| ResultColumn {
                        name: c.name().to_string(),
                        data_type: column_type_to_sql_name(c.column_type()).to_string(),
                        nullable: true,
                    })
                    .collect(),
                rows: Vec::new(),
            }),
            QueryItem::Row(row) => {
                let cells = row.into_iter().map(column_data_to_cell).collect();
                match sets.last_mut() {
                    Some(set) => set.rows.push(cells),
                    None => sets.push(MaterializedResultSet {
                        columns: Vec::new(),
                        rows: vec![cells],
                    }),
                }
            }
            QueryItem::Info(_) | QueryItem::Done(_) => {}
        }
    }
    Ok(sets)
}

/// Run catalog queries in order, one result set each.
async fn run_catalog(
    client: &mut TdsClient,
    queries: &[CatalogQuery],
) -> StudioResult<Vec<MaterializedResultSet>> {
    let mut out = Vec::with_capacity(queries.len());
    for q in queries {
        let set = simple_rows(client, &q.text)
            .await?
            .into_iter()
            .next()
            .unwrap_or(MaterializedResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        out.push(set);
    }
    Ok(out)
}

fn as_results<'a>(
    queries: &'a [CatalogQuery],
    sets: &'a [MaterializedResultSet],
) -> Vec<CatalogResult<'a>> {
    queries
        .iter()
        .zip(sets)
        .map(|(q, s)| CatalogResult {
            id: &q.id,
            columns: &s.columns,
            rows: &s.rows,
        })
        .collect()
}

/// Server version → graph profile (`AS NODE`/`MATCH` from 2017,
/// `SHORTEST_PATH` from 2019).
pub async fn probe(client: &mut TdsClient) -> StudioResult<GraphEngineProfile> {
    let queries = SqlServerGraph.probe_queries();
    let sets = run_catalog(client, &queries).await?;
    let version = sets
        .first()
        .and_then(|s| s.rows.first())
        .and_then(|r| r.first())
        .and_then(sqlly_intel::graph::catalog::cell_text);
    Ok(resolve_graph_profile(
        DatabaseType::SqlServer,
        &GraphProbe {
            server_version: version.as_deref(),
            extensions: &[],
        },
    ))
}

/// The current database's implicit graph, or `None` when it has no node or
/// edge tables.
pub async fn load_graph(client: &mut TdsClient) -> StudioResult<Option<PropertyGraph>> {
    let queries = SqlServerGraph.list_graphs_queries();
    let sets = run_catalog(client, &queries).await?;
    let graphs = SqlServerGraph
        .parse_graphs(&as_results(&queries, &sets))
        .map_err(|e| sqlly_core::StudioError::QueryExecution(e.to_string()))?;
    Ok(graphs.into_iter().next())
}

/// Indexes on node/edge tables with pseudo-columns folded back.
pub async fn load_existing_indexes(
    client: &mut TdsClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<ExistingIndex>> {
    let q = [existing_indexes_query()];
    let sets = run_catalog(client, &q).await?;
    let results = as_results(&q, &sets);
    Ok(results
        .first()
        .map(|r| parse_existing_indexes(r, graph))
        .unwrap_or_default())
}

/// Ordinary tables with keys and foreign keys (input to the FK generator).
pub async fn load_relational_schema(client: &mut TdsClient) -> StudioResult<Vec<RelTable>> {
    let queries = relational_schema_queries();
    let sets = run_catalog(client, &queries).await?;
    Ok(parse_relational_schema(&as_results(&queries, &sets)))
}

/// Run every stats query for the stats panel.
pub async fn run_stats(
    client: &mut TdsClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<(StatsQuery, MaterializedResultSet)>> {
    let mut out = Vec::new();
    for q in SqlServerGraph.stats_queries(graph) {
        let set = simple_rows(client, &q.sql)
            .await?
            .into_iter()
            .next()
            .unwrap_or(MaterializedResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        out.push((q, set));
    }
    Ok(out)
}

/// Estimated showplan XML for `sql` (compiled, not executed). `SET
/// SHOWPLAN_XML` must be alone in its batch, so this is three batches on
/// one connection; the setting is turned off again even when the
/// statement fails to compile.
pub async fn estimated_plan_xml(client: &mut TdsClient, sql: &str) -> StudioResult<String> {
    crate::tds::execute_batch_on_client(client, "SET SHOWPLAN_XML ON").await?;
    let result = simple_rows(client, sql).await;
    let off = crate::tds::execute_batch_on_client(client, "SET SHOWPLAN_XML OFF").await;
    let sets = result?;
    off?;
    let mut xml = String::new();
    for set in sets {
        for row in set.rows {
            if let Some(text) = row.first().and_then(sqlly_intel::graph::catalog::cell_text) {
                xml.push_str(&text);
            }
        }
    }
    Ok(xml)
}
