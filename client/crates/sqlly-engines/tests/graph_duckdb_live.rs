//! Live DuckDB DuckPGQ graph tests (feature 17 engine slice).
//!
//! These need the real `duckpgq` community extension, which DuckDB downloads
//! on `INSTALL duckpgq FROM community`, so every test is `#[ignore]` and also
//! skips unless `SQLLY_GRAPH_DUCKDB_PATH` is set. DuckDB runs in-process; no
//! server or container is involved. `SQLLY_GRAPH_DUCKDB_PATH` names a
//! directory to create the test databases in (kept afterwards, for
//! inspection); any other value uses a temporary directory.
//!
//! ```text
//! SQLLY_GRAPH_DUCKDB_PATH=/tmp/sqlly-graph-duckdb \
//!   cargo test -p sqlly-engines --test graph_duckdb_live -- --ignored --test-threads=1
//! ```
//!
//! Each test opens its own database file: a DuckPGQ crash invalidates the
//! whole instance, so tests must never share one.

#![cfg(not(target_arch = "wasm32"))]

use serde_json::json;
use sqlly_core::{
    ConnectionProfile, DatabaseType, EventBus, SecretProvider, SecretRef, StudioError, row_channel,
};
use sqlly_engines::duckdb::{
    DuckDbClient, execute_batch_on_client, execute_on_client, graph, open_client,
    query_rows_on_client,
};
use sqlly_intel::graph::engines::duckpgq::paths::ShortestPathRequest;
use sqlly_intel::graph::{ExpandDirection, ExpandRequest};
use std::path::PathBuf;

fn live_dir() -> Option<(PathBuf, Option<tempfile::TempDir>)> {
    let value = std::env::var("SQLLY_GRAPH_DUCKDB_PATH")
        .ok()
        .filter(|v| !v.is_empty())?;
    let path = PathBuf::from(&value);
    if path.is_dir() || std::fs::create_dir_all(&path).is_ok() && path.is_dir() {
        return Some((path, None));
    }
    let tmp = tempfile::tempdir().ok()?;
    Some((tmp.path().to_path_buf(), Some(tmp)))
}

fn profile(file: &std::path::Path) -> ConnectionProfile {
    let mut p = ConnectionProfile::sql_login(
        "duckpgq-live",
        file.to_string_lossy().as_ref(),
        "",
        SecretRef {
            provider: SecretProvider::InMemory,
            key: String::new(),
        },
    );
    p.database_type = DatabaseType::DuckDb;
    p.server = file.to_string_lossy().to_string();
    p
}

async fn fresh(dir: &std::path::Path, name: &str) -> (ConnectionProfile, DuckDbClient) {
    let file = dir.join(format!("{name}.duckdb"));
    let _ = std::fs::remove_file(&file);
    let _ = std::fs::remove_file(dir.join(format!("{name}.duckdb.wal")));
    let p = profile(&file);
    let client = open_client(&p).await.expect("open duckdb");
    (p, client)
}

const SEED: &str = "
    INSTALL duckpgq FROM community;
    CREATE TABLE Person(id BIGINT PRIMARY KEY, name VARCHAR, age INT);
    CREATE TABLE City(id BIGINT PRIMARY KEY, name VARCHAR);
    CREATE TABLE knows(id BIGINT, src BIGINT, dst BIGINT, since INT);
    CREATE TABLE lives(person_id BIGINT, city_id BIGINT);
    INSERT INTO Person VALUES (1,'Ann',30),(2,'Bob',40),(3,'Cy',50),(4,'Di',22),(5,'Ed',33);
    INSERT INTO City VALUES (10,'Oslo'),(11,'Rome');
    INSERT INTO knows VALUES (100,1,2,2010),(101,2,3,2012),(102,3,5,2015);
    INSERT INTO lives VALUES (1,10),(2,10),(3,11);";

const CREATE_GRAPH: &str = "CREATE PROPERTY GRAPH social
  VERTEX TABLES (Person PROPERTIES (id, name, age) LABEL Person, City PROPERTIES (id, name) LABEL Place)
  EDGE TABLES (
    knows SOURCE KEY (src) REFERENCES Person (id) DESTINATION KEY (dst) REFERENCES Person (id) PROPERTIES (id, since) LABEL Knows,
    lives SOURCE KEY (person_id) REFERENCES Person (id) DESTINATION KEY (city_id) REFERENCES City (id) LABEL LivesIn
  )";

/// Run a script the way a query tab does (through the graph hook).
async fn run(client: &DuckDbClient, p: &ConnectionProfile, sql: &str) -> Result<(), StudioError> {
    let events = EventBus::new(1024);
    // A bus nobody listens to fails every send; the app always has a listener.
    let _sub = events.subscribe();
    let (tx, mut rx) = row_channel(1024);
    let drain = tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let r = execute_on_client(client, p, sql, &events, Some(&tx)).await;
    drop(tx);
    let _ = drain.await;
    r
}

async fn seeded(dir: &std::path::Path, name: &str) -> (ConnectionProfile, DuckDbClient) {
    let (p, client) = fresh(dir, name).await;
    execute_batch_on_client(&client, SEED)
        .await
        .expect("seed (needs network for INSTALL)");
    // No LOAD, no SET: the hook must switch DuckPGQ on by itself.
    run(&client, &p, CREATE_GRAPH)
        .await
        .expect("create graph through the hook");
    (p, client)
}

#[tokio::test]
#[ignore = "downloads the duckpgq extension; set SQLLY_GRAPH_DUCKDB_PATH"]
async fn hook_activates_duckpgq_and_catalog_loads() {
    let Some((dir, _tmp)) = live_dir() else {
        return;
    };
    let (p, client) = seeded(&dir, "activate").await;
    let probe = graph::probe(&client).await.unwrap();
    assert!(
        probe.installed && probe.loaded && probe.has_graph_catalog,
        "{probe:?}"
    );
    let profile = graph::graph_profile(&client).await.unwrap();
    assert_eq!(
        profile.primary(),
        Some(sqlly_lang::graph::GraphDialect::DuckPgq)
    );
    run(
        &client,
        &p,
        "FROM GRAPH_TABLE (social MATCH (a:Person)-[k:Knows]->(b:Person) COLUMNS (a.name, b.name AS friend))",
    )
    .await
    .expect("GRAPH_TABLE runs");
    let graphs = graph::load_graphs(&client).await.unwrap();
    assert_eq!(graphs.len(), 1);
    assert_eq!(graphs[0].vertex_labels(), vec!["Person", "Place"]);
    assert_eq!(graphs[0].vertex("Person").unwrap().key, vec!["id"]);
}

#[tokio::test]
#[ignore = "downloads the duckpgq extension; set SQLLY_GRAPH_DUCKDB_PATH"]
async fn generated_ddl_round_trips() {
    use sqlly_intel::graph::GraphSqlGen;
    use sqlly_intel::graph::engines::duckpgq::DuckPgqGraph;
    let Some((dir, _tmp)) = live_dir() else {
        return;
    };
    let (p, client) = seeded(&dir, "ddl").await;
    let g = graph::load_graphs(&client).await.unwrap().remove(0);
    let mut copy = g.clone();
    copy.name = "social_copy".to_string();
    let ddl = DuckPgqGraph.create_graph_ddl(&copy).unwrap();
    run(&client, &p, &ddl).await.expect("generated DDL runs");
    let graphs = graph::load_graphs(&client).await.unwrap();
    let back = graphs.iter().find(|x| x.name == "social_copy").unwrap();
    assert_eq!(back.vertex_tables, g.vertex_tables);
    assert_eq!(back.edge_tables, g.edge_tables);
    run(&client, &p, &DuckPgqGraph.drop_graph_ddl(back).unwrap())
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "downloads the duckpgq extension; set SQLLY_GRAPH_DUCKDB_PATH"]
async fn expand_shortest_path_and_user_paths() {
    let Some((dir, _tmp)) = live_dir() else {
        return;
    };
    let (_p, client) = seeded(&dir, "paths").await;
    let g = graph::load_graphs(&client).await.unwrap().remove(0);
    let next = graph::expand(
        &client,
        &g,
        &ExpandRequest {
            vertex_table: "Person".to_string(),
            key: vec![json!(1)],
            direction: ExpandDirection::Outgoing,
            edge_labels: Vec::new(),
            limit: 50,
        },
    )
    .await
    .unwrap();
    assert!(next.node("Person:2").is_some() && next.node("City:10").is_some());

    let path = graph::shortest_path(
        &client,
        &g,
        &ShortestPathRequest {
            vertex_table: "Person".to_string(),
            from_key: vec![json!(1)],
            to_key: Some(vec![json!(5)]),
            edge_table: None,
            direction: ExpandDirection::Outgoing,
            max_hops: Some(5),
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        path.paths[0].nodes,
        vec!["Person:1", "Person:2", "Person:3", "Person:5"]
    );

    let back = graph::shortest_path(
        &client,
        &g,
        &ShortestPathRequest {
            vertex_table: "Person".to_string(),
            from_key: vec![json!(5)],
            to_key: Some(vec![json!(1)]),
            edge_table: None,
            direction: ExpandDirection::Incoming,
            max_hops: Some(5),
            limit: 10,
        },
    )
    .await
    .unwrap();
    assert_eq!(
        back.paths[0].nodes,
        vec!["Person:5", "Person:3", "Person:2", "Person:1"]
    );

    let sql = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id = 1)-[k:Knows]->{1,4}(b:Person) COLUMNS (a.id AS a_id, b.id AS b_id, vertices(p) AS vs, edges(p) AS es))";
    let result = query_rows_on_client(&client, sql, &[])
        .await
        .unwrap()
        .remove(0);
    let r = graph::result_graph(&client, sql, &result, &g)
        .await
        .unwrap();
    assert_eq!(r.paths.iter().map(|p| p.nodes.len()).max(), Some(4));
    assert!(r.edge("Knows:Person:3->Person:5").is_some());
}

#[tokio::test]
#[ignore = "downloads the duckpgq extension; set SQLLY_GRAPH_DUCKDB_PATH"]
async fn stats_and_summary() {
    let Some((dir, _tmp)) = live_dir() else {
        return;
    };
    let (_p, client) = seeded(&dir, "stats").await;
    let g = graph::load_graphs(&client).await.unwrap().remove(0);
    let stats = graph::stats(&client, &g).await.unwrap();
    assert!(!stats.is_empty());
    let summary = graph::summary(&client, &g).await.unwrap();
    let knows = summary.iter().find(|s| s.table == "knows").unwrap();
    assert_eq!(knows.edge_count, Some(3));
    let person = summary.iter().find(|s| s.table == "Person").unwrap();
    assert_eq!(person.vertex_count, Some(5));
}

#[tokio::test]
#[ignore = "downloads the duckpgq extension; set SQLLY_GRAPH_DUCKDB_PATH"]
async fn rowid_gap_is_refused_before_duckpgq_crashes() {
    let Some((dir, _tmp)) = live_dir() else {
        return;
    };
    let (p, client) = seeded(&dir, "gap").await;
    run(
        &client,
        &p,
        "DELETE FROM Person WHERE id = 2; INSERT INTO Person VALUES (2, 'Bob', 40);",
    )
    .await
    .unwrap();
    let sql = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id = 1)-[k:Knows]->{1,3}(b:Person) COLUMNS (b.id))";
    match run(&client, &p, sql).await {
        Err(StudioError::QueryExecutionMessage(m)) => {
            assert_eq!(m.key(), Some("services.duckdb.graph.rowid_gap"));
        }
        other => panic!("expected the row-id gap refusal, got {other:?}"),
    }
    // The database is still usable (DuckPGQ never ran the query).
    run(&client, &p, "SELECT count(*) FROM Person")
        .await
        .unwrap();
}

#[tokio::test]
#[ignore = "downloads the duckpgq extension; set SQLLY_GRAPH_DUCKDB_PATH"]
async fn unsupported_forms_get_a_hint() {
    let Some((dir, _tmp)) = live_dir() else {
        return;
    };
    let (p, client) = seeded(&dir, "hints").await;
    match run(
        &client,
        &p,
        "ALTER PROPERTY GRAPH social ADD VERTEX TABLES (lives)",
    )
    .await
    {
        Err(StudioError::QueryExecutionMessage(m)) => {
            assert_eq!(m.key(), Some("services.duckdb.graph.failed_with_hint"));
            assert!(
                m.fallback().contains("CREATE OR REPLACE"),
                "{}",
                m.fallback()
            );
        }
        other => panic!("expected a hinted parse error, got {other:?}"),
    }
}
