//! Native PostgreSQL (SQL/PGQ on 19+, Apache AGE) graph support (feature 17 engine slice).
//!
//! The pure catalog/SQL contract for this engine lives in
//! `sqlly_intel::graph::engines` (pg_pgq.rs, pg_age.rs); this module holds only what needs a live
//! connection: running the catalog/probe queries through this engine's client,
//! session setup the graph dialect needs, and decoding engine-specific result
//! shapes into what `sqlly_intel::graph::result` reads. Owner: see
//! `docs/graph/ownership.md`.
//!
//! Apache AGE part:
//! - [`prepare_age_session`] runs on every PostgreSQL-family connect
//!   ([`super::open_client`]): when the `age` extension is installed it
//!   loads the library and appends `ag_catalog` to the search path, so
//!   `cypher()` queries typed in the editor work straight away. Failures
//!   are swallowed: a user who may not `LOAD` gets the session unchanged.
//! - [`run_catalog_queries`] runs `GraphCatalog` queries over the simple
//!   query protocol, which returns every value as text. That is the form
//!   AGE's `agtype` and `graphid` need (the extended protocol has no decoder
//!   for them), and the same form the editor's result grid gets.
//! - [`probe_graph_profile`], [`load_age_graphs`] and [`run_age_stats`]
//!   are what the schema tree (feature 6) and stats panel (feature 20) call.

pub mod pgq;

use sqlly_core::{CellValue, MaterializedResultSet, ResultColumn, StudioResult};
use sqlly_intel::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalog};
use sqlly_intel::graph::engines::pg_age::{self, AGE_INSTALLED_SQL, AgeGraph};
use sqlly_intel::graph::engines::pg_pgq::postgres_probe_query;
use sqlly_intel::graph::sqlgen::{GraphSqlGen, StatsQuery};
use sqlly_lang::graph::{GraphEngineProfile, PropertyGraph};
use sqlly_lang::sqlmodel::DatabaseType;
use tokio_postgres::SimpleQueryMessage;

use super::{PgClient, to_query_error};

/// PostgreSQL flavours where the AGE extension can exist (the same list
/// `resolve_graph_profile` treats as PostgreSQL).
pub fn may_have_age(db: DatabaseType) -> bool {
    use DatabaseType::*;
    matches!(
        db,
        Postgres
            | AmazonAuroraPostgres
            | AmazonRdsPostgres
            | AzurePostgresFlexible
            | CloudSqlPostgres
            | Neon
            | Supabase
    )
}

/// One simple-protocol statement as a materialized, all-text result set
/// (the last result set when the text holds several statements).
pub async fn simple_query_text(
    client: &PgClient,
    sql: &str,
) -> StudioResult<MaterializedResultSet> {
    let messages = client
        .client
        .simple_query(sql)
        .await
        .map_err(to_query_error)?;
    let mut out = MaterializedResultSet::default();
    for message in messages {
        match message {
            SimpleQueryMessage::RowDescription(columns) => {
                out = MaterializedResultSet {
                    columns: columns
                        .iter()
                        .map(|c| ResultColumn {
                            name: c.name().to_string(),
                            data_type: String::new(),
                            nullable: true,
                        })
                        .collect(),
                    rows: Vec::new(),
                };
            }
            SimpleQueryMessage::Row(row) => {
                if out.columns.is_empty() {
                    out.columns = row
                        .columns()
                        .iter()
                        .map(|c| ResultColumn {
                            name: c.name().to_string(),
                            data_type: String::new(),
                            nullable: true,
                        })
                        .collect();
                }
                out.rows.push(
                    (0..row.len())
                        .map(|i| match row.get(i) {
                            Some(v) => CellValue::String(v.to_string()),
                            None => CellValue::Null,
                        })
                        .collect(),
                );
            }
            _ => {}
        }
    }
    Ok(out)
}

/// Make the session ready for Apache AGE when the extension is installed.
/// Returns whether AGE is installed. Never fails the connection.
pub async fn prepare_age_session(client: &PgClient) -> bool {
    let installed = matches!(
        simple_query_text(client, AGE_INSTALLED_SQL).await,
        Ok(r) if !r.rows.is_empty()
    );
    if installed {
        for sql in pg_age::session_setup_sql() {
            // `LOAD` needs superuser unless AGE sits in $libdir/plugins; the
            // search path change works for everyone.
            let _ = client.client.batch_execute(sql).await;
        }
    }
    installed
}

/// Run catalog queries, keeping each result under its query id.
pub async fn run_catalog_queries(
    client: &PgClient,
    queries: &[CatalogQuery],
) -> StudioResult<Vec<(String, MaterializedResultSet)>> {
    let mut out = Vec::with_capacity(queries.len());
    for q in queries {
        out.push((q.id.clone(), simple_query_text(client, &q.text).await?));
    }
    Ok(out)
}

fn as_results(sets: &[(String, MaterializedResultSet)]) -> Vec<CatalogResult<'_>> {
    sets.iter()
        .map(|(id, r)| CatalogResult {
            id,
            columns: &r.columns,
            rows: &r.rows,
        })
        .collect()
}

/// Probe the server's graph support (PostgreSQL 19 SQL/PGQ, AGE).
pub async fn probe_graph_profile(
    client: &PgClient,
    db: DatabaseType,
) -> StudioResult<GraphEngineProfile> {
    let sets = run_catalog_queries(client, &[postgres_probe_query()]).await?;
    Ok(pg_age::profile_from_probe(db, &as_results(&sets)).unwrap_or_default())
}

/// Every AGE graph with its labels; with `sample`, also the property names
/// and edge connections sampled from the stored elements (one query per
/// label, so large graphs with many labels may prefer to sample lazily).
pub async fn load_age_graphs(client: &PgClient, sample: bool) -> StudioResult<Vec<PropertyGraph>> {
    let sets = run_catalog_queries(client, &AgeGraph.list_graphs_queries()).await?;
    let mut graphs = AgeGraph
        .parse_graphs(&as_results(&sets))
        .map_err(|e| sqlly_core::StudioError::QueryExecution(e.to_string()))?;
    if sample {
        for g in &mut graphs {
            let samples =
                run_catalog_queries(client, &AgeGraph.sample_properties_queries(g)).await?;
            AgeGraph
                .apply_property_samples(g, &as_results(&samples))
                .map_err(|e| sqlly_core::StudioError::QueryExecution(e.to_string()))?;
        }
    }
    Ok(graphs)
}

/// Run every stats query for `graph` (feature 20).
pub async fn run_age_stats(
    client: &PgClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<(StatsQuery, MaterializedResultSet)>> {
    let mut out = Vec::new();
    for q in AgeGraph.stats_queries(graph) {
        let r = simple_query_text(client, &q.sql).await?;
        out.push((q, r));
    }
    Ok(out)
}
