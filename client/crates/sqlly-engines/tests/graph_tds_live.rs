//! Live SQL Server graph tests (features 1-4, 6, 7, 10-12, 17-20 on SQL
//! Server). Opt-in through `SQLLY_GRAPH_SQLSERVER_URL`; the test skips
//! silently when it is absent, so a plain `cargo test` never touches a
//! server. The VM stage runs it against the `sqlly-graph-mssql` container:
//!
//! ```text
//! SQLLY_GRAPH_SQLSERVER_URL='sqlserver://sa:SqllyGraph%232026@10.211.55.2:55640/master' \
//!   cargo test -p sqlly-engines --test graph_tds_live -- --nocapture
//! ```
//!
//! The URL is `sqlserver://user:password@host:port/database` with the
//! password percent-encoded (`#` is `%23`). The test (re)creates the
//! `GraphDemo` database from `tests/fixtures/graph/sqlserver_social.sql`
//! and works only inside it; everything runs in one test function because
//! the steps share that database.

#![cfg(not(target_arch = "wasm32"))]

use serde_json::Value;
use sqlly_core::{ConnectionProfile, MaterializedResultSet, SecretProvider, SecretRef};
use sqlly_engines::tds::graph::{
    estimated_plan_xml, load_existing_indexes, load_graph, load_relational_schema, probe,
    run_stats, simple_rows,
};
use sqlly_engines::tds::{TdsClient, execute_batch_on_client, open_client};
use sqlly_intel::graph::engines::sqlserver::SqlServerGraph;
use sqlly_intel::graph::engines::sqlserver::diagnostics::{Code, diagnostics};
use sqlly_intel::graph::engines::sqlserver::fk_graph::{FkGraphOptions, draft_graph_from_fks};
use sqlly_intel::graph::engines::sqlserver::plan_hops::annotate_plan;
use sqlly_intel::graph::engines::sqlserver::results::extract_sqlserver_graph;
use sqlly_intel::graph::extract_graph;
use sqlly_intel::graph::sqlgen::{ExpandDirection, ExpandRequest, GraphSqlGen, StatsKind};
use sqlly_lang::graph::GraphDialect;

const SEED: &str = include_str!("fixtures/graph/sqlserver_social.sql");

fn live_target() -> Option<String> {
    std::env::var("SQLLY_GRAPH_SQLSERVER_URL")
        .ok()
        .filter(|v| !v.is_empty())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = s
                .get(i + 1..i + 3)
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `sqlserver://user:password@host:port/database`.
fn profile_from_url(url: &str) -> ConnectionProfile {
    let rest = url
        .split_once("://")
        .map(|(_, r)| r)
        .expect("sqlserver://user:password@host:port/db");
    let (cred, hostpart) = rest.rsplit_once('@').expect("user:password@ in the URL");
    let (user, password) = cred.split_once(':').unwrap_or((cred, ""));
    let (hostport, db) = hostpart.split_once('/').unwrap_or((hostpart, "master"));
    let (host, port) = hostport.rsplit_once(':').unwrap_or((hostport, "1433"));
    let mut p = ConnectionProfile::sql_login(
        "graph-live",
        host,
        percent_decode(user),
        SecretRef {
            provider: SecretProvider::InMemory,
            key: percent_decode(password),
        },
    );
    p.port = port.parse().expect("port");
    p.database = Some(if db.is_empty() {
        "master".into()
    } else {
        db.into()
    });
    p.encrypt = true;
    p.trust_server_certificate = true;
    p
}

async fn run_script(client: &mut TdsClient, script: &str) {
    let mut batch = String::new();
    for line in script.lines() {
        if line.trim().eq_ignore_ascii_case("go") {
            if !batch.trim().is_empty() {
                execute_batch_on_client(client, &batch)
                    .await
                    .unwrap_or_else(|e| panic!("{e}\n{batch}"));
            }
            batch.clear();
        } else {
            batch.push_str(line);
            batch.push('\n');
        }
    }
    if !batch.trim().is_empty() {
        execute_batch_on_client(client, &batch)
            .await
            .unwrap_or_else(|e| panic!("{e}\n{batch}"));
    }
}

async fn rows(client: &mut TdsClient, sql: &str) -> MaterializedResultSet {
    simple_rows(client, sql)
        .await
        .unwrap_or_else(|e| panic!("{e}\n{sql}"))
        .into_iter()
        .next()
        .expect("a result set")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn live_sqlserver_graph_end_to_end() {
    let Some(url) = live_target() else {
        eprintln!("skipping: SQLLY_GRAPH_SQLSERVER_URL is not set");
        return;
    };
    let profile = profile_from_url(&url);
    let mut client = open_client(&profile).await.expect("connect");

    // 17: version probe.
    let prof = probe(&mut client).await.expect("probe");
    assert!(prof.dialects.contains(&GraphDialect::SqlServer), "{prof:?}");
    assert!(prof.shortest_path, "SQL Server 2019+ has SHORTEST_PATH");

    run_script(&mut client, SEED).await;
    execute_batch_on_client(&mut client, "USE GraphDemo")
        .await
        .expect("use");

    // 6: catalog → implicit graph.
    let g = load_graph(&mut client)
        .await
        .expect("catalog")
        .expect("a graph");
    assert_eq!(g.vertex_labels(), vec!["City", "Company", "Person"]);
    assert_eq!(
        g.edge_labels(),
        vec!["friendOf", "livesIn", "locatedIn", "worksAt"]
    );
    assert_eq!(
        g.edge_labels_between(Some("Person"), Some("City")),
        vec!["livesIn"]
    );
    assert_eq!(g.vertex("Person").unwrap().key, vec!["id"]);
    assert!(g.validate().is_empty(), "{:?}", g.validate());

    // 4: the lints describe what the server really does.
    let impossible = "SELECT p1.name FROM Person p1, livesIn l, Person p2 WHERE MATCH(p1-(l)->p2)";
    assert!(
        diagnostics(impossible, Some(&g))
            .iter()
            .any(|d| d.code == Code::ImpossibleEdge)
    );
    assert_eq!(
        rows(&mut client, impossible).await.rows.len(),
        0,
        "an impossible edge returns nothing"
    );
    let cross =
        "SELECT p1.name FROM Person p1, friendOf f, Person p2, City c WHERE MATCH(p1-(f)->p2)";
    assert!(
        diagnostics(cross, Some(&g))
            .iter()
            .any(|d| d.code == Code::UnusedGraphTable)
    );
    assert_eq!(
        rows(&mut client, cross).await.rows.len(),
        14 * 3,
        "City is cross joined"
    );
    // 1/4: every error we predict is the error the server raises.
    for (sql, code) in [
        (
            "SELECT p1.name FROM Person p1, friendOf f, Person p2 WHERE NOT MATCH(p1-(f)->p2)",
            Code::MatchCombinedWithOrNot,
        ),
        (
            "SELECT p1.name FROM Person p1 JOIN friendOf f ON 1=1 JOIN Person p2 ON 1=1 WHERE MATCH(p1-(f)->p2)",
            Code::MatchWithJoin,
        ),
        (
            "SELECT p1.name FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(p1-(f)->p2)",
            Code::ForPathUnused,
        ),
        (
            "SELECT p1.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))",
            Code::MustBeForPath,
        ),
        (
            "SELECT p1.name FROM Person p1, Person f, Person p2 WHERE MATCH(p1-(f)->p2)",
            Code::NotAnEdgeTable,
        ),
        (
            "SELECT p1.name, p2.name FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))",
            Code::ForPathColumnWithoutAggregate,
        ),
        (
            "SELECT p1.name FROM Person p1, friendOf f, Customer p2 WHERE MATCH(p1-(f)->p2)",
            Code::NotANodeTable,
        ),
        (
            "SELECT p1.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p2-(f)->p1)",
            Code::EdgeReused,
        ),
    ] {
        let ours = diagnostics(sql, Some(&g));
        let d = ours
            .iter()
            .find(|d| d.code == code)
            .unwrap_or_else(|| panic!("{code:?} not raised for {sql}: {ours:?}"));
        let msg = match simple_rows(&mut client, sql).await {
            Ok(_) => panic!("the server accepted {sql}"),
            Err(e) => e.to_string(),
        };
        let number = d.server_error().expect("server error number").to_string();
        assert!(
            msg.contains(&number),
            "{sql}: server said {msg}, we expected {number}"
        );
    }

    // 11: expand Alice (Person 1) outgoing; neighbours merge by key.
    let queries = SqlServerGraph
        .expand_queries(
            &g,
            &ExpandRequest {
                vertex_table: "Person".into(),
                key: vec![Value::from(1)],
                direction: ExpandDirection::Outgoing,
                edge_labels: vec![],
                limit: 50,
            },
        )
        .expect("expand");
    let mut neighbours = Vec::new();
    for q in &queries {
        let set = rows(&mut client, &q.sql).await;
        let part = extract_graph(&set.columns, &set.rows, &q.bindings);
        for n in part.nodes {
            if n.id != "Person:1" {
                neighbours.push(n.id);
            }
        }
    }
    neighbours.sort();
    assert_eq!(
        neighbours,
        vec!["City:1", "Company:1", "Person:2", "Person:3", "Person:5"]
    );
    // By graph id too (tables without a key).
    let by_gid = SqlServerGraph
        .expand_queries(
            &g,
            &ExpandRequest {
                vertex_table: "Person".into(),
                key: vec![Value::from("#0")],
                direction: ExpandDirection::Outgoing,
                edge_labels: vec!["livesIn".into()],
                limit: 50,
            },
        )
        .expect("expand by graph id");
    let set = rows(&mut client, &by_gid[0].sql).await;
    assert_eq!(set.rows.len(), 1, "Alice lives in one city");

    // 10/12: user MATCH results → graph, SHORTEST_PATH → paths.
    let sql = "SELECT p1.id, p1.name, f.since, p2.id, p2.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p2)";
    let set = rows(&mut client, sql).await;
    let view = extract_sqlserver_graph(sql, &set.columns, &set.rows, &g).expect("graph");
    assert_eq!(
        view.nodes.len(),
        10,
        "everyone with a friendOf edge (not Mallory)"
    );
    assert_eq!(view.edges.len(), 14);
    let sql = "SELECT p1.id, p1.name, STRING_AGG(p2.id, '->') WITHIN GROUP (GRAPH PATH) AS ids, STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) AS names, STRING_AGG(f.since, '->') WITHIN GROUP (GRAPH PATH) AS years FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+)) AND p1.id = 1";
    let set = rows(&mut client, sql).await;
    let view = extract_sqlserver_graph(sql, &set.columns, &set.rows, &g).expect("paths");
    assert_eq!(view.paths.len(), set.rows.len());
    let longest = view.paths.iter().max_by_key(|p| p.nodes.len()).unwrap();
    assert_eq!(longest.nodes.first().map(String::as_str), Some("Person:1"));
    assert!(longest.nodes.len() >= 4, "{longest:?}");

    // 20: stats.
    let stats = run_stats(&mut client, &g).await.expect("stats");
    let count = |k: &StatsKind| {
        stats
            .iter()
            .find(|(q, _)| &q.kind == k)
            .and_then(|(_, s)| s.rows.first()?.first().cloned())
    };
    assert_eq!(
        count(&StatsKind::VertexCount {
            vertex_table: "Person".into()
        }),
        Some(sqlly_core::CellValue::I64(11))
    );
    assert_eq!(
        count(&StatsKind::EdgeCount {
            edge_table: "friendOf".into()
        }),
        Some(sqlly_core::CellValue::I64(14))
    );
    assert_eq!(
        count(&StatsKind::OrphanCount {
            vertex_table: "Person".into()
        }),
        Some(sqlly_core::CellValue::I64(1)),
        "Mallory"
    );

    // 19: index advice before and after creating one.
    let existing = load_existing_indexes(&mut client, &g)
        .await
        .expect("indexes");
    assert_eq!(SqlServerGraph.index_advice(&g, &existing).len(), 8);
    execute_batch_on_client(
        &mut client,
        "CREATE INDEX ix_live ON dbo.friendOf ($from_id, $to_id)",
    )
    .await
    .expect("create index");
    let existing = load_existing_indexes(&mut client, &g)
        .await
        .expect("indexes");
    let advice = SqlServerGraph.index_advice(&g, &existing);
    assert_eq!(advice.len(), 7, "{advice:?}");
    for a in &advice {
        execute_batch_on_client(&mut client, &a.ddl)
            .await
            .unwrap_or_else(|e| panic!("{e}: {}", a.ddl));
    }
    let existing = load_existing_indexes(&mut client, &g)
        .await
        .expect("indexes");
    assert!(SqlServerGraph.index_advice(&g, &existing).is_empty());

    // 18: plan hop annotations from a real estimated plan.
    run_script(&mut client, SEED).await; // back to no indexes
    execute_batch_on_client(&mut client, "USE GraphDemo")
        .await
        .expect("use");
    let sql = "SELECT p1.name, c.name FROM dbo.Person p1, dbo.friendOf f, dbo.Person p2, dbo.livesIn l, dbo.City c WHERE MATCH(p1-(f)->p2-(l)->c) AND p1.id = 1";
    let xml = estimated_plan_xml(&mut client, sql).await.expect("plan");
    let plan = sqlly_intel::plans::parse_showplan_xml_multi(&xml)
        .expect("plan parses")
        .remove(0);
    let map = annotate_plan(&plan);
    assert_eq!(map.hops.len(), 2);
    assert!(map.hops.iter().all(|h| !h.operators.is_empty()), "{map:?}");
    assert!(
        map.hops.iter().all(|h| h.edge_scan.is_some()),
        "no indexes yet: {map:?}"
    );

    // 7: graph from foreign keys, run and queried.
    let tables = load_relational_schema(&mut client)
        .await
        .expect("relational schema");
    let draft = draft_graph_from_fks(
        &tables,
        &FkGraphOptions {
            target_schema: "graph_live".into(),
            ..FkGraphOptions::default()
        },
    );
    assert!(draft.warnings.is_empty(), "{:?}", draft.warnings);
    run_script(&mut client, &draft.script).await;
    let set = rows(
        &mut client,
        "SELECT c.Name, p.Title FROM graph_live.Customer c, graph_live.Orders_Customer oc, graph_live.Orders o, graph_live.OrderLine ol, graph_live.Product p WHERE MATCH(c<-(oc)-o-(ol)->p)",
    )
    .await;
    assert_eq!(set.rows.len(), 4);

    // Leave GraphDemo as the fixture made it: the docs shots and the demo
    // reels read its graph, and these tables would show up in it.
    run_script(
        &mut client,
        "DROP TABLE graph_live.OrderLine;\nDROP TABLE graph_live.Orders_Customer;\n\
         DROP TABLE graph_live.Customer;\nDROP TABLE graph_live.Orders;\n\
         DROP TABLE graph_live.Product;\nDROP SCHEMA graph_live;",
    )
    .await;
}
