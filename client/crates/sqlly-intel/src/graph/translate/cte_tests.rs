use super::*;
use crate::graph::translate::parse_create_property_graphs;
use sqlly_lang::graph::model::sample_social_graph;
use sqlly_lang::graph::{EdgeConnection, EdgeTable, TableRef, VertexTable};
use sqlly_testkit::GoldenTest;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/graph_translate");

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{DIR}/{name}"))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .replace("\r\n", "\n")
}

fn golden(actual: &str, name: &str) {
    let path = format!("{DIR}/{name}");
    assert!(
        GoldenTest::compare(actual, &path).unwrap_or(false),
        "golden {name} differs; got:\n{actual}\n(rerun with SQLLY_UPDATE_GOLDEN=1 to accept)"
    );
}

fn org() -> Vec<PropertyGraph> {
    parse_create_property_graphs(&fixture("org_graph.sql"), Dialect::Postgres)
}

#[test]
fn org_chart_cte_becomes_a_pattern() {
    let r = rewrite_recursive_cte(&fixture("org_cte.sql"), &org(), Dialect::Postgres).unwrap();
    golden(&r.sql, "org_cte.rewritten.sql");
    assert_eq!(r.graph, "org.chart");
    assert_eq!(r.dropped, vec!["depth", "path", "cycle guard"]);
    assert_eq!(r.lines_before, 25);
    assert!(r.lines_after < 10, "{}", r.sql);
    assert!(
        r.sql
            .contains("MATCH (boss IS employee WHERE boss.name = 'Priya Nair')")
    );
    assert!(r.sql.contains("<-[IS reports_to]-{1,10}(e IS employee)"));
    assert!(
        r.sql
            .contains("COLUMNS (e.name, e.title, e.dept))\nORDER BY name;")
    );
}

#[test]
fn anchor_on_the_start_row_gives_a_zero_minimum() {
    let sql = "WITH RECURSIVE sub (emp_id, name, lvl) AS (
  SELECT e.emp_id, e.name, 0 FROM org.employee e WHERE e.name = 'Priya Nair'
  UNION ALL
  SELECT x.emp_id, x.name, s.lvl + 1 FROM org.employee x, sub s WHERE x.manager_id = s.emp_id AND s.lvl <= 2
)
SELECT s.name FROM sub s WHERE s.name <> 'Priya Nair'";
    let r = rewrite_recursive_cte(sql, &org(), Dialect::Postgres).unwrap();
    assert!(
        r.sql
            .contains("(root IS employee WHERE root.name = 'Priya Nair')"),
        "{}",
        r.sql
    );
    // lvl 0 at the start, `<= 2` allows rows up to lvl 3: 0..3 hops.
    assert!(
        r.sql.contains("<-[IS reports_to]-{0,3}(e IS employee)"),
        "{}",
        r.sql
    );
    assert!(r.sql.contains("COLUMNS (e.name)) AS s"), "{}", r.sql);
    assert_eq!(r.dropped, vec!["lvl"]);
}

#[test]
fn children_of_a_key_value() {
    let sql = "WITH RECURSIVE t AS (
  SELECT emp.emp_id, emp.name FROM org.employee AS emp WHERE emp.manager_id = 2
  UNION ALL
  SELECT emp.emp_id, emp.name FROM org.employee AS emp JOIN t ON emp.manager_id = t.emp_id
)
SELECT name FROM t";
    let r = rewrite_recursive_cte(sql, &org(), Dialect::Postgres).unwrap();
    assert!(
        r.sql
            .contains("(parent IS employee WHERE parent.emp_id = 2)"),
        "{}",
        r.sql
    );
    assert!(
        r.sql.contains("<-[IS reports_to]-+(emp IS employee)"),
        "{}",
        r.sql
    );
    assert!(r.notes.iter().any(|n| n.key == "unbounded"));
}

#[test]
fn refuses_what_a_pattern_cannot_return() {
    let uses_depth = fixture("org_cte.sql").replace(
        "SELECT name, title, dept FROM chain",
        "SELECT name, depth FROM chain",
    );
    let err = rewrite_recursive_cte(&uses_depth, &org(), Dialect::Postgres).unwrap_err();
    assert!(
        matches!(&err, CteRewriteError::Unsupported(m) if m.contains("depth")),
        "{err}"
    );

    let other_filter = fixture("org_cte.sql").replace(
        "WHERE c.depth < 10",
        "WHERE c.depth < 10 AND e.dept = 'Engineering'",
    );
    let err = rewrite_recursive_cte(&other_filter, &org(), Dialect::Postgres).unwrap_err();
    assert!(matches!(err, CteRewriteError::Unsupported(_)));

    let err = rewrite_recursive_cte(&fixture("org_cte.sql"), &[], Dialect::Postgres).unwrap_err();
    assert!(matches!(err, CteRewriteError::NoGraph(_)));
    assert_eq!(
        rewrite_recursive_cte("SELECT 1", &org(), Dialect::Postgres).unwrap_err(),
        CteRewriteError::NoRecursiveCte
    );
    assert!(rewrite_recursive_cte(&fixture("org_cte.sql"), &org(), Dialect::SqlServer).is_err());
}

#[test]
fn pattern_lowers_to_the_recursive_cte_fallback() {
    let l = lower_graph_tables(
        &fixture("org_pattern.sql"),
        &org(),
        Dialect::Postgres,
        FallbackOptions::default(),
    )
    .unwrap();
    golden(&l.sql, "org_pattern.lowered.pg.sql");
    assert!(l.recursive);
    assert_eq!(l.graphs, vec!["org.chart"]);
    assert!(
        l.sql
            .starts_with("-- SQLly: graph org.chart pattern with {1,10} run as a recursive CTE.")
    );
    assert!(
        l.sql
            .contains("WITH RECURSIVE hop1 (start_1, end_1, depth) AS (")
    );
    assert!(
        l.sql
            .contains("JOIN org.employee AS e ON e.manager_id = h.end_1")
    );
}

#[test]
fn fallback_dialects() {
    let pattern = fixture("org_pattern.sql");
    let oracle = lower_graph_tables(
        &pattern,
        &org(),
        Dialect::Oracle,
        FallbackOptions::default(),
    )
    .unwrap();
    golden(&oracle.sql, "org_pattern.lowered.oracle.sql");
    assert!(
        oracle
            .sql
            .contains("\nWITH hop1 (start_1, end_1, depth) AS (")
    );
    assert!(
        !oracle.sql.contains(" AS e "),
        "Oracle has no AS before table aliases"
    );

    let wide = pattern.replace("{1,10}", "{1,150}");
    let tsql = lower_graph_tables(
        &wide,
        &org(),
        Dialect::SqlServer,
        FallbackOptions::default(),
    )
    .unwrap();
    assert!(tsql.sql.contains("\nWITH hop1"));
    assert!(
        tsql.sql.trim_end().ends_with("OPTION (MAXRECURSION 150);"),
        "{}",
        tsql.sql
    );

    let sqlite = lower_graph_tables(
        &pattern,
        &org(),
        Dialect::Sqlite,
        FallbackOptions::default(),
    )
    .unwrap();
    assert!(sqlite.sql.contains("WITH RECURSIVE hop1"));
}

#[test]
fn fixed_hops_become_joins() {
    let g = sample_social_graph();
    let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person WHERE a.name = 'Ann')-[k IS Knows]->(b IS Person)-[IS WorksAt]->(c IS Company) COLUMNS (b.name AS friend, k.since, c.name AS company)) AS t";
    let l = lower_graph_tables(sql, &[g], Dialect::Postgres, FallbackOptions::default()).unwrap();
    golden(&l.sql, "social_joins.lowered.sql");
    assert!(!l.recursive);
    assert!(
        l.sql.contains("JOIN knows AS k ON k.person_id = a.id"),
        "{}",
        l.sql
    );
    assert!(
        l.sql
            .contains("JOIN person AS b ON k.other_person_id = b.id"),
        "{}",
        l.sql
    );
    assert!(
        l.sql.contains(") AS t"),
        "keeps the user's alias: {}",
        l.sql
    );
}

#[test]
fn undirected_and_unbounded_hops() {
    let g = sample_social_graph();
    let any = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[IS Knows]-(b IS Person) COLUMNS (a.name AS x, b.name AS y))";
    let l = lower_graph_tables(
        any,
        std::slice::from_ref(&g),
        Dialect::MySql,
        FallbackOptions::default(),
    )
    .unwrap();
    assert!(l.sql.contains(" OR "), "{}", l.sql);
    assert!(l.sql.contains(") AS g"), "{}", l.sql);

    let star = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[IS Knows]->+(b IS Person) COLUMNS (b.name))";
    let l = lower_graph_tables(
        star,
        std::slice::from_ref(&g),
        Dialect::Postgres,
        FallbackOptions { unbounded_max: 7 },
    )
    .unwrap();
    assert!(l.sql.contains("h.depth < 7"), "{}", l.sql);
    assert!(l.notes.iter().any(|n| n.key == "unbounded_capped"));

    let mixed = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[IS Likes]->{1,3}(b IS Post) COLUMNS (b.title))";
    let err =
        lower_graph_tables(mixed, &[g], Dialect::Postgres, FallbackOptions::default()).unwrap_err();
    assert!(matches!(err, CteRewriteError::Unsupported(m) if m.contains("lead back")));
}

#[test]
fn lowering_errors() {
    assert_eq!(
        lower_graph_tables(
            "SELECT 1",
            &org(),
            Dialect::Postgres,
            FallbackOptions::default()
        )
        .unwrap_err(),
        CteRewriteError::NoGraphTable
    );
    let err = lower_graph_tables(
        &fixture("org_pattern.sql"),
        &[],
        Dialect::Postgres,
        FallbackOptions::default(),
    )
    .unwrap_err();
    assert!(matches!(err, CteRewriteError::NoGraph(n) if n == "org.chart"));
}

#[test]
fn round_trip_pattern_rewrite_and_lowering_agree_on_shape() {
    // CTE -> pattern -> CTE fallback keeps the start filter and the bound.
    let r = rewrite_recursive_cte(&fixture("org_cte.sql"), &org(), Dialect::Postgres).unwrap();
    let l = lower_graph_tables(
        &r.sql,
        &org(),
        Dialect::Postgres,
        FallbackOptions::default(),
    )
    .unwrap();
    assert!(l.sql.contains("WHERE s.name = 'Priya Nair'"), "{}", l.sql);
    assert!(l.sql.contains("h.depth < 10"), "{}", l.sql);
    assert!(l.sql.contains(">= 1"), "{}", l.sql);
}

#[test]
fn detection() {
    assert!(looks_like_recursive_cte(
        &fixture("org_cte.sql"),
        Dialect::Postgres
    ));
    assert!(!looks_like_recursive_cte(
        "WITH a AS (SELECT 1) SELECT * FROM a",
        Dialect::Postgres
    ));
    assert!(looks_like_graph_table(&fixture("org_pattern.sql")));
    assert!(!looks_like_graph_table("SELECT graph_table_name FROM t"));
}

#[test]
fn never_panics_on_prefixes() {
    let graphs = org();
    for text in [fixture("org_cte.sql"), fixture("org_pattern.sql")] {
        for cut in 0..text.len() {
            if text.is_char_boundary(cut) {
                let _ = rewrite_recursive_cte(&text[..cut], &graphs, Dialect::Postgres);
                let _ = lower_graph_tables(
                    &text[..cut],
                    &graphs,
                    Dialect::Postgres,
                    FallbackOptions::default(),
                );
            }
        }
    }
}

fn sqlserver_graph() -> PropertyGraph {
    use sqlly_lang::graph::{EdgeEndpoint, LabelDef};
    let mut g = PropertyGraph::new("graph");
    g.vertex_tables.push(VertexTable {
        alias: "Person".into(),
        table: TableRef::new(None, "Person"),
        key: Vec::new(),
        labels: vec![LabelDef::new("Person", &["name"])],
    });
    g.edge_tables.push(EdgeTable {
        alias: "Knows".into(),
        table: TableRef::new(None, "Knows"),
        key: Vec::new(),
        connections: vec![EdgeConnection {
            source: EdgeEndpoint {
                vertex: "Person".into(),
                ..EdgeEndpoint::default()
            },
            destination: EdgeEndpoint {
                vertex: "Person".into(),
                ..EdgeEndpoint::default()
            },
        }],
        labels: vec![LabelDef::new("Knows", &[])],
    });
    g
}

#[test]
fn sql_server_graph_tables_use_node_ids() {
    let g = [sqlserver_graph()];
    let sql = "SELECT * FROM GRAPH_TABLE (graph MATCH (a IS Person WHERE a.name = 'Ann')-[IS Knows]->{1,3}(b IS Person)-[IS Knows]->(c IS Person) COLUMNS (c.name))";
    let l = lower_graph_tables(sql, &g, Dialect::SqlServer, FallbackOptions::default()).unwrap();
    golden(&l.sql, "sqlserver_nodes.lowered.sql");
    assert!(
        l.sql.contains(
            "SELECT GRAPH_ID_FROM_NODE_ID(s.$node_id), GRAPH_ID_FROM_NODE_ID(s.$node_id), 0"
        ),
        "{}",
        l.sql
    );
    assert!(
        l.sql
            .contains("JOIN Knows AS e ON GRAPH_ID_FROM_NODE_ID(e.$from_id) = h.end_1"),
        "{}",
        l.sql
    );
    assert!(
        l.sql
            .contains("OBJECT_ID_FROM_NODE_ID(e.$to_id) = OBJECT_ID('Person')"),
        "{}",
        l.sql
    );
    assert!(
        l.sql
            .contains("JOIN Knows AS e2 ON e2.$from_id = b.$node_id"),
        "{}",
        l.sql
    );
    assert!(
        l.sql.contains("JOIN Person AS c ON e2.$to_id = c.$node_id"),
        "{}",
        l.sql
    );
}

#[test]
fn non_ascii_after_the_rewritten_alias_never_panics() {
    let sql = fixture("org_cte.sql").replace(
        "SELECT name, title, dept FROM chain ORDER BY name;",
        "SELECT name FROM chain c whé日本;",
    );
    let _ = rewrite_recursive_cte(&sql, &org(), Dialect::Postgres);
}
