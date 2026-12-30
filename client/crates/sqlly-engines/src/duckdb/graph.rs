//! Native DuckDB DuckPGQ graph support (feature 17 engine slice).
//!
//! The pure catalog/SQL contract for this engine lives in
//! `sqlly_intel::graph::engines::duckpgq`; this module holds only what needs
//! a live connection: running its probe and catalog queries through a
//! [`DuckDbClient`], switching DuckPGQ on for the session, the row-id gap
//! guard, and turning results into [`GraphResult`]s.
//!
//! [`prepare_script`] runs before every script on a DuckDB connection
//! ([`super::execute_on_client`]). Scripts without graph SQL cost one
//! lowercase scan and nothing else. Scripts with graph SQL get DuckPGQ loaded
//! and its grammar activated when it is installed, and variable-length path
//! queries over vertex tables with row-id gaps are refused before they can
//! invalidate the database. [`PreparedScript::explain`] adds a hint to the
//! parse error when graph SQL still fails (DuckPGQ missing, or a form it
//! does not accept).

use super::{
    DuckDbClient, execute_batch_on_client, extension_downloads_allowed, query_rows_on_client,
};
use sqlly_core::event::MaterializedResultSet;
use sqlly_core::{DisplayMessage, StudioError, StudioResult};
use sqlly_intel::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalog};
use sqlly_intel::graph::engines::duckpgq::DuckPgqGraph;
use sqlly_intel::graph::engines::duckpgq::check::{
    self, GAP_COUNTS_ID, GAP_TABLES_ID, Issue, RowidGap,
};
use sqlly_intel::graph::engines::duckpgq::paths::{
    self, PathQuery, ShortestPathRequest, path_prefix,
};
use sqlly_intel::graph::engines::duckpgq::session::{
    self, DuckPgqProbe, SetupHint, plan_session_setup, scan_script,
};
use sqlly_intel::graph::engines::duckpgq::stats::{self, ElementSummary};
use sqlly_intel::graph::{ExpandRequest, GraphResult, GraphSqlGen, StatsQuery, extract_graph};
use sqlly_lang::graph::{GraphEngineProfile, PropertyGraph};

/// Run catalog queries in order, keeping each result under its id.
async fn run_queries(
    client: &DuckDbClient,
    queries: &[CatalogQuery],
) -> StudioResult<Vec<(String, MaterializedResultSet)>> {
    let mut out = Vec::with_capacity(queries.len());
    for q in queries {
        let mut sets = query_rows_on_client(client, &q.text, &[]).await?;
        let set = if sets.is_empty() {
            MaterializedResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            }
        } else {
            sets.remove(0)
        };
        out.push((q.id.clone(), set));
    }
    Ok(out)
}

fn as_results(sets: &[(String, MaterializedResultSet)]) -> Vec<CatalogResult<'_>> {
    sets.iter()
        .map(|(id, set)| CatalogResult {
            id,
            columns: &set.columns,
            rows: &set.rows,
        })
        .collect()
}

fn catalog_error(e: impl std::fmt::Display) -> StudioError {
    StudioError::QueryExecution(e.to_string())
}

/// What DuckDB and DuckPGQ look like on this connection.
pub async fn probe(client: &DuckDbClient) -> StudioResult<DuckPgqProbe> {
    Ok(probe_and_list(client).await?.0)
}

/// The probe, and whether DuckDB could list its extensions for it.
async fn probe_and_list(client: &DuckDbClient) -> StudioResult<(DuckPgqProbe, bool)> {
    let (sets, listed) = match run_queries(client, &DuckPgqGraph.probe_queries()).await {
        Ok(sets) => (sets, true),
        Err(error) => {
            tracing::debug!(%error, "duckdb did not list its extensions");
            let query = session::probe_query_without_list();
            (run_queries(client, &[query]).await?, false)
        }
    };
    let probe = session::parse_probe(&as_results(&sets)).map_err(catalog_error)?;
    Ok((probe, listed))
}

/// The graph profile for this connection (feeds
/// `gpui::graph::capability::graph_feature`).
pub async fn graph_profile(client: &DuckDbClient) -> StudioResult<GraphEngineProfile> {
    Ok(probe(client).await?.profile(extension_downloads_allowed()))
}

/// Load DuckPGQ and activate its grammar on this connection when it is
/// installed (and this build may load extensions). Returns the probe taken
/// afterwards. Never installs anything.
pub async fn activate(client: &DuckDbClient) -> StudioResult<DuckPgqProbe> {
    let before = probe(client).await?;
    let usage = session::ScriptGraphUse {
        uses_graph_syntax: true,
        ..Default::default()
    };
    let plan = plan_session_setup(usage, &before, extension_downloads_allowed());
    if plan.statements.is_empty() {
        return Ok(before);
    }
    for statement in &plan.statements {
        execute_batch_on_client(client, statement).await?;
    }
    probe(client).await
}

/// The outcome of [`prepare_script`]: what to say if the script still fails.
#[derive(Debug, Clone, Default)]
pub struct PreparedScript {
    hint: Option<SetupHint>,
    issues: Vec<Issue>,
}

impl PreparedScript {
    /// The error to report for a failed script: DuckDB's message, plus why
    /// graph SQL failed when we know.
    pub fn explain(&self, message: String) -> StudioError {
        if !session::is_graph_parse_failure(&message) {
            return StudioError::QueryExecution(message);
        }
        let hint = match (self.hint, self.issues.first()) {
            (Some(h), _) => DisplayMessage::new(h.key(), h.english()),
            (None, Some(issue)) => DisplayMessage::new(issue.kind.key(), issue.kind.english()),
            (None, None) => return StudioError::QueryExecution(message),
        };
        let fallback = format!("{message}\n\n{}", hint.fallback());
        StudioError::QueryExecutionMessage(
            DisplayMessage::new("services.duckdb.graph.failed_with_hint", fallback)
                .with_arg("error", message)
                .with_message_arg("hint", hint),
        )
    }
}

fn gap_error(gap: &RowidGap) -> StudioError {
    StudioError::QueryExecutionMessage(
        DisplayMessage::new(RowidGap::KEY, gap.english()).with_arg("table_name", gap.table.clone()),
    )
}

/// Get a connection ready for `sql`: switch DuckPGQ on if the script uses
/// it, and refuse variable-length path queries that would crash DuckPGQ.
/// Cheap for scripts that don't mention graphs.
pub async fn prepare_script(client: &DuckDbClient, sql: &str) -> StudioResult<PreparedScript> {
    prepare_script_with(client, sql, extension_downloads_allowed()).await
}

async fn prepare_script_with(
    client: &DuckDbClient,
    sql: &str,
    loading_allowed: bool,
) -> StudioResult<PreparedScript> {
    let usage = scan_script(sql);
    if !usage.any() {
        return Ok(PreparedScript::default());
    }
    let (probe, listed) = match probe_and_list(client).await {
        Ok(found) => found,
        // Never block a script because the probe failed.
        Err(error) => {
            tracing::debug!(%error, "duckpgq probe failed");
            return Ok(PreparedScript::default());
        }
    };
    let plan = plan_session_setup(usage, &probe, loading_allowed);
    for statement in &plan.statements {
        if let Err(error) = execute_batch_on_client(client, statement).await {
            // INSTALL can fail offline; the script's own statement will
            // report the real error.
            tracing::debug!(%error, statement, "duckpgq session setup failed");
            break;
        }
    }
    let prepared = PreparedScript {
        // Not known to be missing: DuckDB's own message has to do.
        hint: plan.hint.filter(|_| listed),
        issues: if usage.uses_graph_syntax {
            check::check_statement(sql)
        } else {
            Vec::new()
        },
    };
    if probe.has_graph_catalog
        && let Some(gap) = find_rowid_gap(client, sql).await
    {
        return Err(gap_error(&gap));
    }
    Ok(prepared)
}

/// The first vertex table a variable-length pattern in `sql` would walk
/// whose row ids have gaps. Guard-query failures read as "no gap".
pub async fn find_rowid_gap(client: &DuckDbClient, sql: &str) -> Option<RowidGap> {
    let uses = check::quantified_uses(sql);
    let tables_query = check::gap_tables_query(&uses)?;
    let sets = run_queries(client, &[tables_query]).await.ok()?;
    let results = as_results(&sets);
    let tables = check::parse_gap_tables(results.iter().find(|r| r.id == GAP_TABLES_ID)?, &uses);
    let counts_query = check::gap_counts_query(&tables)?;
    let sets = run_queries(client, &[counts_query]).await.ok()?;
    let results = as_results(&sets);
    check::parse_gap_counts(results.iter().find(|r| r.id == GAP_COUNTS_ID)?)
        .into_iter()
        .next()
}

/// Every DuckPGQ graph in the current database (feature 6). Works without
/// the extension loaded: the definitions are ordinary rows.
pub async fn load_graphs(client: &DuckDbClient) -> StudioResult<Vec<PropertyGraph>> {
    let probe = probe(client).await?;
    if !probe.has_graph_catalog {
        return Ok(Vec::new());
    }
    let sets = run_queries(client, &DuckPgqGraph.list_graphs_queries()).await?;
    DuckPgqGraph
        .parse_graphs(&as_results(&sets))
        .map_err(catalog_error)
}

/// The next hop from one vertex (feature 11): relational SQL over the
/// graph's tables, merged into one result.
pub async fn expand(
    client: &DuckDbClient,
    graph: &PropertyGraph,
    request: &ExpandRequest,
) -> StudioResult<GraphResult> {
    let queries = DuckPgqGraph
        .expand_queries(graph, request)
        .map_err(catalog_error)?;
    let mut out = GraphResult::default();
    let mut offset = 0;
    for q in queries {
        let mut sets = query_rows_on_client(client, &q.sql, &[]).await?;
        if sets.is_empty() {
            continue;
        }
        let set = sets.remove(0);
        let rows = set.rows.len();
        out.merge(extract_graph(&set.columns, &set.rows, &q.bindings), offset);
        offset += rows;
    }
    Ok(out)
}

/// Shortest paths from one vertex (feature 12). Needs DuckPGQ; activates
/// it first.
pub async fn shortest_path(
    client: &DuckDbClient,
    graph: &PropertyGraph,
    request: &ShortestPathRequest,
) -> StudioResult<GraphResult> {
    let PathQuery { sql, spec } =
        paths::shortest_path_query(&DuckPgqGraph, graph, request).map_err(catalog_error)?;
    activate(client).await?;
    if let Some(gap) = find_rowid_gap(client, &sql).await {
        return Err(gap_error(&gap));
    }
    let mut sets = query_rows_on_client(client, &sql, &[]).await?;
    let Some(set) = (!sets.is_empty()).then(|| sets.remove(0)) else {
        return Ok(GraphResult::default());
    };
    Ok(spec.decode(&set.columns, &set.rows))
}

/// A user's DuckPGQ result as a graph (feature 10), with any
/// `vertices(p)` / `edges(p)` row ids resolved into real paths (12).
pub async fn result_graph(
    client: &DuckDbClient,
    sql: &str,
    result: &MaterializedResultSet,
    graph: &PropertyGraph,
) -> StudioResult<GraphResult> {
    let detected = paths::detect_rowid_paths(sql, &result.columns, graph);
    let mut lookups: Vec<CatalogQuery> = Vec::new();
    for (n, p) in detected.iter().enumerate() {
        lookups.extend(p.lookup_queries(&path_prefix(n), &result.columns, &result.rows));
    }
    let sets = run_queries(client, &lookups).await?;
    Ok(paths::user_result_graph(
        sql,
        &result.columns,
        &result.rows,
        graph,
        &as_results(&sets),
    ))
}

/// The relational stats queries (feature 20) with their results. These run
/// without the extension.
pub async fn stats(
    client: &DuckDbClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<(StatsQuery, MaterializedResultSet)>> {
    let mut out = Vec::new();
    for q in DuckPgqGraph.stats_queries(graph) {
        let mut sets = query_rows_on_client(client, &q.sql, &[]).await?;
        let set = if sets.is_empty() {
            MaterializedResultSet {
                columns: Vec::new(),
                rows: Vec::new(),
            }
        } else {
            sets.remove(0)
        };
        out.push((q, set));
    }
    Ok(out)
}

/// DuckPGQ's own `summarize_property_graph` (degree quartiles, isolated
/// vertices). Needs DuckPGQ; activates it first.
pub async fn summary(
    client: &DuckDbClient,
    graph: &PropertyGraph,
) -> StudioResult<Vec<ElementSummary>> {
    activate(client).await?;
    let sets = run_queries(client, &[stats::summary_query(graph)]).await?;
    let results = as_results(&sets);
    Ok(results
        .iter()
        .find(|r| r.id == stats::SUMMARY_ID)
        .map(stats::parse_summary)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    //! Hermetic: plain in-process DuckDB, no extension. The catalog table is
    //! created by hand with DuckPGQ's exact DDL (copied from DuckDB 2.0.1 +
    //! duckpgq `7e300af593`), so the catalog, expand, stats, gap-guard and
    //! row-id lookup SQL all run on the real engine without a download.

    use super::super::{MEMORY_DATABASE, open_client, open_client_as};
    use super::*;
    use serde_json::json;
    use sqlly_core::{ConnectionProfile, SecretProvider, SecretRef};
    use sqlly_intel::graph::ExpandDirection;

    const DUCKPGQ_INTERNAL_DDL: &str = "CREATE TABLE __duckpgq_internal(property_graph VARCHAR, table_name VARCHAR, \"label\" VARCHAR, is_vertex_table BOOLEAN, source_table VARCHAR, source_pk VARCHAR[], source_fk VARCHAR[], destination_table VARCHAR, destination_pk VARCHAR[], destination_fk VARCHAR[], discriminator VARCHAR, sub_labels VARCHAR[], \"catalog\" VARCHAR, \"schema\" VARCHAR, source_catalog VARCHAR, source_schema VARCHAR, destination_catalog VARCHAR, destination_schema VARCHAR, properties VARCHAR[], column_aliases VARCHAR[], graph_catalog VARCHAR, graph_schema VARCHAR, verified BOOLEAN)";

    const SEED: &str = "
        CREATE TABLE Person(id BIGINT PRIMARY KEY, name VARCHAR, age INT);
        CREATE TABLE City(id BIGINT PRIMARY KEY, name VARCHAR);
        CREATE TABLE knows(id BIGINT, src BIGINT, dst BIGINT, since INT);
        CREATE TABLE lives(person_id BIGINT, city_id BIGINT);
        INSERT INTO Person VALUES (1,'Ann',30),(2,'Bob',40),(3,'Cy',50),(4,'Di',22),(5,'Ed',33);
        INSERT INTO City VALUES (10,'Oslo'),(11,'Rome');
        INSERT INTO knows VALUES (100,1,2,2010),(101,2,3,2012),(102,3,5,2015);
        INSERT INTO lives VALUES (1,10),(2,10),(3,11);";

    /// The rows DuckPGQ wrote for the social graph.
    const CATALOG_ROWS: &str = "
        INSERT INTO __duckpgq_internal VALUES
        ('social','Person','Person',true,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'','',NULL,NULL,NULL,NULL,['age','id','name'],['age','id','name'],'memory','main',true),
        ('social','City','Place',true,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,'','',NULL,NULL,NULL,NULL,['id','name'],['id','name'],'memory','main',true),
        ('social','knows','Knows',false,'Person',['id'],['src'],'Person',['id'],['dst'],NULL,NULL,'','','','','','',['dst','id','since','src'],['dst','id','since','src'],'memory','main',true),
        ('social','lives','LivesIn',false,'Person',['id'],['person_id'],'City',['id'],['city_id'],NULL,NULL,'','','','','','',['city_id','person_id'],['city_id','person_id'],'memory','main',true);";

    async fn client_with_graph() -> (tempfile::TempDir, DuckDbClient) {
        let (dir, _, client) = graph_file().await;
        (dir, client)
    }

    async fn graph_file() -> (tempfile::TempDir, ConnectionProfile, DuckDbClient) {
        let dir = tempfile::tempdir().unwrap();
        let mut p = ConnectionProfile::sql_login(
            "duckdb",
            MEMORY_DATABASE,
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        p.database_type = sqlly_core::DatabaseType::DuckDb;
        p.server = dir.path().join("g.duckdb").to_string_lossy().to_string();
        let client = open_client(&p).await.unwrap();
        execute_batch_on_client(&client, SEED).await.unwrap();
        execute_batch_on_client(&client, DUCKPGQ_INTERNAL_DDL)
            .await
            .unwrap();
        execute_batch_on_client(&client, CATALOG_ROWS)
            .await
            .unwrap();
        (dir, p, client)
    }

    /// With files closed, DuckDB fails to list its extensions once the user's
    /// folder for them exists. The check of long paths must still be made.
    #[tokio::test]
    async fn an_unreadable_extension_folder_does_not_switch_the_guard_off() {
        let (dir, mut p, client) = graph_file().await;
        execute_batch_on_client(
            &client,
            "DELETE FROM Person WHERE id = 2; INSERT INTO Person VALUES (2,'Bob',40);",
        )
        .await
        .unwrap();
        let place = "SELECT library_version || '/' || (SELECT platform FROM pragma_platform()) \
                     FROM pragma_version()";
        let sets = query_rows_on_client(&client, place, &[]).await.unwrap();
        let sqlly_core::CellValue::String(place) = &sets[0].rows[0][0] else {
            panic!("no version");
        };
        std::fs::create_dir_all(dir.path().join("ext").join(place)).unwrap();
        drop(client);
        p.startup_sql = Some(format!(
            "SET extension_directory = '{}'",
            dir.path().join("ext").display()
        ));
        let client = open_client_as(&p, true).await.unwrap();
        let list = "SELECT count(*) FROM duckdb_extensions()";
        let listed = query_rows_on_client(&client, list, &[]).await;
        assert!(listed.is_err(), "the folder could be read");

        let found = probe(&client).await.unwrap();
        assert!(found.has_graph_catalog && !found.loaded, "{found:?}");
        assert_eq!(load_graphs(&client).await.unwrap().len(), 1);
        let long = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id = 1)-[k:Knows]->{1,3}(b:Person) COLUMNS (b.id))";
        match prepare_script_with(&client, long, true).await {
            Err(StudioError::QueryExecutionMessage(m)) => assert_eq!(m.key(), Some(RowidGap::KEY)),
            other => panic!("expected the gap refusal, got {other:?}"),
        }
        let short =
            "FROM GRAPH_TABLE (social MATCH (a:Person)-[k:Knows]->(b:Person) COLUMNS (b.id))";
        let prepared = prepare_script_with(&client, short, true).await.unwrap();
        assert!(prepared.hint.is_none());
    }

    #[tokio::test]
    async fn probe_sees_the_catalog_table() {
        let (_dir, client) = client_with_graph().await;
        let p = probe(&client).await.unwrap();
        assert!(p.has_graph_catalog);
        assert!(p.server_version.unwrap().starts_with('v'));
        assert!(p.major.is_some());
    }

    #[tokio::test]
    async fn graphs_load_from_the_real_catalog_queries() {
        let (_dir, client) = client_with_graph().await;
        let graphs = load_graphs(&client).await.unwrap();
        assert_eq!(graphs.len(), 1);
        let g = &graphs[0];
        assert_eq!(g.vertex_labels(), vec!["Person", "Place"]);
        assert_eq!(g.vertex("Person").unwrap().key, vec!["id"]);
        let age = &g.vertex("Person").unwrap().labels[0].properties[0];
        assert_eq!(
            (age.name.as_str(), age.data_type.as_deref()),
            ("age", Some("INTEGER"))
        );
        assert_eq!(
            g.edge("lives").unwrap().connections[0].destination.vertex,
            "City"
        );
    }

    #[tokio::test]
    async fn no_catalog_table_means_no_graphs() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = ConnectionProfile::sql_login(
            "duckdb",
            MEMORY_DATABASE,
            "",
            SecretRef {
                provider: SecretProvider::InMemory,
                key: String::new(),
            },
        );
        p.database_type = sqlly_core::DatabaseType::DuckDb;
        p.server = dir
            .path()
            .join("empty.duckdb")
            .to_string_lossy()
            .to_string();
        let client = open_client(&p).await.unwrap();
        assert!(load_graphs(&client).await.unwrap().is_empty());
        // A plain script is untouched and costs no probe.
        let prepared = prepare_script(&client, "select 1").await.unwrap();
        assert!(prepared.hint.is_none());
    }

    #[tokio::test]
    async fn expand_merges_both_directions() {
        let (_dir, client) = client_with_graph().await;
        let g = &load_graphs(&client).await.unwrap()[0];
        let r = expand(
            &client,
            g,
            &ExpandRequest {
                vertex_table: "Person".to_string(),
                key: vec![json!(2)],
                direction: ExpandDirection::Both,
                edge_labels: Vec::new(),
                limit: 50,
            },
        )
        .await
        .unwrap();
        let mut ids: Vec<&str> = r.nodes.iter().map(|n| n.id.as_str()).collect();
        ids.sort();
        assert_eq!(ids, vec!["City:10", "Person:1", "Person:2", "Person:3"]);
        assert!(r.edge("Knows:Person:1->Person:2").is_some());
        assert!(r.edge("Knows:Person:2->Person:3").is_some());
        assert!(r.edge("LivesIn:Person:2->City:10").is_some());
    }

    #[tokio::test]
    async fn stats_run_on_duckdb() {
        let (_dir, client) = client_with_graph().await;
        let g = &load_graphs(&client).await.unwrap()[0];
        let results = stats(&client, g).await.unwrap();
        let orphans: Vec<String> = results
            .iter()
            .filter(|(q, _)| matches!(q.kind, sqlly_intel::graph::StatsKind::OrphanCount { .. }))
            .map(|(_, set)| format!("{:?}", set.rows[0][0]))
            .collect();
        // Di (4) knows nobody and lives nowhere; every city has a resident.
        assert_eq!(orphans, vec!["I64(1)", "I64(0)"]);
    }

    #[tokio::test]
    async fn rowid_gap_guard_refuses_variable_length_paths() {
        let (_dir, client) = client_with_graph().await;
        let sql = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id = 1)-[k:Knows]->{1,3}(b:Person) COLUMNS (b.id))";
        assert!(find_rowid_gap(&client, sql).await.is_none());
        // Delete from the middle and re-insert: row ids 0,2,3,4,5.
        execute_batch_on_client(
            &client,
            "DELETE FROM Person WHERE id = 2; INSERT INTO Person VALUES (2,'Bob',40);",
        )
        .await
        .unwrap();
        let gap = find_rowid_gap(&client, sql).await.expect("gap found");
        assert_eq!(gap.table, "Person");
        assert_eq!((gap.rows, gap.rowid_span), (5, 6));
        // Fixed-length patterns are not affected and not checked.
        let fixed =
            "FROM GRAPH_TABLE (social MATCH (a:Person)-[k:Knows]->(b:Person) COLUMNS (b.id))";
        assert!(find_rowid_gap(&client, fixed).await.is_none());
        // The execute hook refuses the script with the keyed message.
        // Loading disallowed so the test never loads a locally installed
        // duckpgq: the guard does not depend on the extension.
        match prepare_script_with(&client, sql, false).await {
            Err(StudioError::QueryExecutionMessage(m)) => {
                assert_eq!(m.key(), Some(RowidGap::KEY));
                assert!(m.fallback().contains("Person"));
            }
            other => panic!("expected the gap refusal, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn rowid_lookups_resolve_user_paths() {
        let (_dir, client) = client_with_graph().await;
        let g = &load_graphs(&client).await.unwrap()[0];
        let sql = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id=1)-[k:Knows]->{1,4}(b:Person) COLUMNS (a.id AS a_id, b.id AS b_id, vertices(p) AS vs, edges(p) AS es))";
        // The rows DuckPGQ returned for this query (row ids are positions).
        let result = query_rows_on_client(
            &client,
            "SELECT * FROM (VALUES (1, 5, [0,1,2,4], [0,1,2]), (1, 2, [0,1], [0])) t(a_id, b_id, vs, es)",
            &[],
        )
        .await
        .unwrap()
        .remove(0);
        let r = result_graph(&client, sql, &result, g).await.unwrap();
        assert_eq!(
            r.paths.iter().map(|p| p.nodes.len()).max(),
            Some(4),
            "{:?}",
            r.paths
        );
        assert_eq!(r.node("Person:5").unwrap().properties["name"], json!("Ed"));
        assert!(r.edge("Knows:Person:3->Person:5").is_some());
    }

    #[test]
    fn explain_adds_hints_only_to_parse_failures() {
        let prepared = PreparedScript {
            hint: Some(SetupHint::NotInstalled),
            issues: Vec::new(),
        };
        match prepared.explain("Parser Error: syntax error at or near \"PROPERTY\"".to_string()) {
            StudioError::QueryExecutionMessage(m) => {
                assert_eq!(m.key(), Some("services.duckdb.graph.failed_with_hint"));
                assert!(m.fallback().contains("INSTALL duckpgq FROM community"));
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            prepared.explain("Constraint Error: duplicate key".to_string()),
            StudioError::QueryExecution(_)
        ));
        let issues = check::check_statement("ALTER PROPERTY GRAPH g ADD VERTEX TABLES (x)");
        let prepared = PreparedScript { hint: None, issues };
        match prepared.explain("Parser Error: syntax error at or near \"PROPERTY\"".to_string()) {
            StudioError::QueryExecutionMessage(m) => {
                assert!(m.fallback().contains("CREATE OR REPLACE"))
            }
            other => panic!("{other:?}"),
        }
    }
}
