//! Live FalkorDB graph tests (feature 17 engine slice). Opt-in through
//! `SQLLY_GRAPH_FALKORDB_URL` (`redis://host:port`, a FalkorDB server such
//! as the `falkordb/falkordb` image); every test skips silently when it is
//! absent, so a plain `cargo test` on a developer Mac never touches a
//! server. The VM stage runs them against the `sqlly-graph-falkor` docker
//! container:
//!
//! `SQLLY_GRAPH_FALKORDB_URL=redis://<host>:55630 cargo test -p sqlly-engines --test graph_redis_live -- --test-threads=1`
//!
//! Each test works on its own graph key (`sqlly_live_<test>`), deletes it
//! first and last, and never touches other keys.

#![cfg(not(target_arch = "wasm32"))]

use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, MaterializedResultSet};
use sqlly_engines::redis::{RedisClient, open_client, profile_from_url, query_rows_on_client};
use sqlly_intel::graph::engines::falkordb::{self as falkor, FalkorDbGraph};
use sqlly_intel::graph::{
    CatalogResult, ExpandDirection, ExpandRequest, GraphCatalog, GraphSqlGen, extract_graph,
    infer_bindings,
};
use sqlly_lang::graph::{GraphDialect, PropertyGraph};

fn live_profile() -> Option<ConnectionProfile> {
    let url = std::env::var("SQLLY_GRAPH_FALKORDB_URL")
        .ok()
        .filter(|v| !v.is_empty())?;
    let mut profile = profile_from_url("falkordb-live", &url).expect("usable URL");
    profile.auto_wrap_rollback = false;
    Some(profile)
}

async fn client() -> Option<(RedisClient, ConnectionProfile)> {
    let profile = live_profile()?;
    let client = open_client(&profile).await.expect("connect to FalkorDB");
    Some((client, profile))
}

async fn run(client: &RedisClient, line: &str) -> MaterializedResultSet {
    query_rows_on_client(client, line)
        .await
        .unwrap_or_else(|e| panic!("{line}: {e}"))
}

fn text(cell: &CellValue) -> String {
    match cell {
        CellValue::String(s) => s.clone(),
        CellValue::I64(n) => n.to_string(),
        CellValue::F64(f) => f.to_string(),
        CellValue::Bool(b) => b.to_string(),
        CellValue::Null => String::new(),
        CellValue::Bytes(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// A small social graph: Alice-KNOWS->Bob-WORKS_AT->Acme, Alice-KNOWS->Carol
/// (Person:Admin), and a lonely Tag.
async fn seed(client: &RedisClient, graph: &str) {
    let _ = query_rows_on_client(client, &format!("GRAPH.DELETE {graph}")).await;
    let stats = run(
        client,
        &falkor::graph_query(
            graph,
            "CREATE (a:Person {name:'Alice', age:34, born: date('1990-05-01')})-[:KNOWS {since:2010}]->(b:Person {name:'Bob', age:29})-[:WORKS_AT {role:'eng'}]->(:Company {name:'Acme', founded:1999}), (a)-[:KNOWS {since:2015}]->(:Person:Admin {name:'Carol', score: 1.5}), (:Tag {name:'lonely'})",
        ),
    )
    .await;
    assert_eq!(stats.columns[0].name, "statistic");
    assert!(
        stats
            .rows
            .iter()
            .any(|r| text(&r[0]) == "Nodes created" && text(&r[1]) == "5"),
        "{:?}",
        stats.rows
    );
}

async fn drop_graph(client: &RedisClient, graph: &str) {
    let _ = query_rows_on_client(client, &format!("GRAPH.DELETE {graph}")).await;
}

/// The sampled schema through the catalog contract.
async fn load_graph(client: &RedisClient, graph: &str) -> PropertyGraph {
    let list = run(client, "GRAPH.LIST").await;
    let results = [CatalogResult {
        id: falkor::LIST_QUERY_ID,
        columns: &list.columns,
        rows: &list.rows,
    }];
    let mut g = FalkorDbGraph
        .parse_graphs(&results)
        .unwrap()
        .into_iter()
        .find(|g| g.name == graph)
        .expect("graph listed by GRAPH.LIST");
    let queries = FalkorDbGraph.sample_properties_queries(&g);
    let mut sets = Vec::new();
    for q in &queries {
        sets.push(run(client, &q.text).await);
    }
    let results: Vec<CatalogResult<'_>> = queries
        .iter()
        .zip(&sets)
        .map(|(q, s)| CatalogResult {
            id: &q.id,
            columns: &s.columns,
            rows: &s.rows,
        })
        .collect();
    FalkorDbGraph
        .apply_property_samples(&mut g, &results)
        .unwrap();
    g
}

#[tokio::test]
async fn probe_detects_the_graph_module() {
    let Some((client, _)) = client().await else {
        return;
    };
    let profile = sqlly_engines::redis::graph::probe(&client, DatabaseType::Redis).await;
    assert_eq!(profile.primary(), Some(GraphDialect::FalkorDb));
    // The catalog's probe text answers through the script path too.
    let modules = run(&client, &FalkorDbGraph.probe_queries()[0].text).await;
    let names = falkor::module_names(&modules.columns, &modules.rows);
    assert!(names.iter().any(|n| n == "graph"), "{names:?}");
}

#[tokio::test]
async fn schema_sampling_builds_labels_types_properties_and_connections() {
    let Some((client, _)) = client().await else {
        return;
    };
    let graph = "sqlly_live_schema";
    seed(&client, graph).await;
    let g = load_graph(&client, graph).await;
    let mut labels = g.vertex_labels();
    labels.sort_unstable();
    assert_eq!(labels, ["Admin", "Company", "Person", "Tag"]);
    let mut types = g.edge_labels();
    types.sort_unstable();
    assert_eq!(types, ["KNOWS", "WORKS_AT"]);
    let person: Vec<(&str, Option<&str>)> = g
        .properties_of_label("Person")
        .into_iter()
        .map(|p| (p.name.as_str(), p.data_type.as_deref()))
        .collect();
    assert!(person.contains(&("age", Some("Integer"))), "{person:?}");
    assert!(person.contains(&("name", Some("String"))));
    assert_eq!(g.properties_of_label("KNOWS")[0].name, "since");
    assert_eq!(
        g.edge_labels_between(Some("Person"), Some("Company")),
        ["WORKS_AT"]
    );
    assert!(g.validate().is_empty(), "{:?}", g.validate());

    // Completion reads the sampled schema.
    let line = format!("GRAPH.QUERY {graph} \"MATCH (a:Person)-[:");
    let c = falkor::complete::complete_falkor(&line, line.len(), std::slice::from_ref(&g))
        .expect("caret in the query");
    assert_eq!(c.items[0].label, "KNOWS");
    drop_graph(&client, graph).await;
}

#[tokio::test]
async fn query_results_decode_into_graph_elements_and_expand_merges() {
    let Some((client, _)) = client().await else {
        return;
    };
    let graph = "sqlly_live_result";
    seed(&client, graph).await;
    let set = run(
        &client,
        &falkor::graph_ro_query(
            graph,
            "MATCH p=(a:Person {name:'Alice'})-[e:KNOWS]->(b) RETURN a, e, b, p, a.name, a.age, b.score, a.born ORDER BY b.name",
        ),
    )
    .await;
    let types: Vec<&str> = set.columns.iter().map(|c| c.data_type.as_str()).collect();
    assert_eq!(
        &types[..6],
        ["node", "edge", "node", "path", "string", "integer"]
    );
    assert_eq!(set.rows.len(), 2);
    assert_eq!(set.rows[0][4], CellValue::String("Alice".into()));
    assert_eq!(set.rows[0][5], CellValue::I64(34));
    assert_eq!(set.rows[1][6], CellValue::F64(1.5));
    assert_eq!(set.rows[0][7], CellValue::String("1990-05-01".into()));

    let bindings = infer_bindings(
        &set.columns,
        set.rows.first().map(Vec::as_slice),
        None,
        None,
    );
    let mut g = extract_graph(&set.columns, &set.rows, &bindings);
    assert_eq!(g.nodes.len(), 3, "{:?}", g.nodes);
    assert_eq!(g.edges.len(), 2);
    let carol = g
        .nodes
        .iter()
        .find(|n| n.properties.get("name").and_then(|v| v.as_str()) == Some("Carol"))
        .expect("Carol");
    assert_eq!(carol.labels, ["Person", "Admin"]);
    assert!(
        g.paths
            .iter()
            .any(|p| p.nodes.len() == 2 && p.edges.len() == 1)
    );

    // Expand Bob (feature 11): the WORKS_AT neighbour merges in, Alice is
    // not duplicated.
    let bob = g
        .nodes
        .iter()
        .find(|n| n.properties.get("name").and_then(|v| v.as_str()) == Some("Bob"))
        .unwrap()
        .id
        .clone();
    let model = load_graph(&client, graph).await;
    let queries = FalkorDbGraph
        .expand_queries(
            &model,
            &ExpandRequest {
                vertex_table: "Person".into(),
                key: vec![serde_json::Value::from(bob.clone())],
                direction: ExpandDirection::Both,
                edge_labels: Vec::new(),
                limit: 50,
            },
        )
        .unwrap();
    let expanded = run(&client, &queries[0].sql).await;
    let next = extract_graph(&expanded.columns, &expanded.rows, &queries[0].bindings);
    g.merge(next, set.rows.len());
    assert_eq!(g.nodes.len(), 4, "Acme joins; Alice and Bob merge");
    assert_eq!(g.neighbors(&bob).len(), 2);
    drop_graph(&client, graph).await;
}

#[tokio::test]
async fn stats_explain_profile_and_options() {
    let Some((client, _)) = client().await else {
        return;
    };
    let graph = "sqlly_live_stats";
    seed(&client, graph).await;
    let model = load_graph(&client, graph).await;
    for q in FalkorDbGraph.stats_queries(&model) {
        let set = run(&client, &q.sql).await;
        assert!(!set.columns.is_empty(), "{}", q.sql);
    }
    let orphans = run(
        &client,
        &falkor::graph_ro_query(
            graph,
            "MATCH (n:Tag) WHERE NOT (n)--() RETURN count(n) AS orphans",
        ),
    )
    .await;
    assert_eq!(orphans.rows[0][0], CellValue::I64(1));

    let explain = run(
        &client,
        &format!("GRAPH.EXPLAIN {graph} \"MATCH (a:Person)-[:KNOWS]->(b) RETURN b.name\""),
    )
    .await;
    assert_eq!(explain.columns[2].name, "operation");
    assert!(explain.rows.len() >= 2);
    let profile = run(
        &client,
        &format!("GRAPH.PROFILE {graph} \"MATCH (a:Person)-[:KNOWS]->(b) RETURN b.name\""),
    )
    .await;
    assert_eq!(profile.columns.len(), 6);
    assert!(
        profile
            .rows
            .iter()
            .all(|r| matches!(r[4], CellValue::I64(_)))
    );

    // A typed TIMEOUT and an explicit --compact both keep working.
    let set = run(
        &client,
        &format!("GRAPH.RO_QUERY {graph} \"MATCH (n:Tag) RETURN n.name\" TIMEOUT 5000"),
    )
    .await;
    assert_eq!(set.rows[0][0], CellValue::String("lonely".into()));
    let set = run(
        &client,
        &format!("GRAPH.RO_QUERY {graph} \"RETURN 1 AS one\" --compact"),
    )
    .await;
    assert_eq!(set.rows[0][0], CellValue::I64(1));
    // A Cypher error names its line.
    let err = query_rows_on_client(
        &client,
        &format!("GRAPH.QUERY {graph} \"MATCH (a RETURN a\""),
    )
    .await
    .unwrap_err();
    assert!(err.to_string().contains("line 1"), "{err}");
    drop_graph(&client, graph).await;
}
