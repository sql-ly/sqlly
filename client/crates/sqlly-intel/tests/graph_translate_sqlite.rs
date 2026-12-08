//! Hermetic end-to-end check of the graph translators (features 15 and 16)
//! on in-process SQLite: the generated SQL is executed, not just compared.
//!
//! - The org-chart recursive CTE, rewritten as a pattern and lowered back to
//!   a recursive CTE, returns the same 18 people as the hand-written CTE.
//! - The friend-of-friend Cypher (plain and Apache AGE), converted to SQL/PGQ
//!   and run through the CTE fallback, returns the five suggestions the demo
//!   verified on Neo4j, PostgreSQL 19 beta 3 and AGE.
//!
//! No server is involved, so this runs everywhere `cargo test` does.

#![cfg(not(target_arch = "wasm32"))]

use rusqlite::Connection;
use sqlly_intel::graph::translate::cte::{
    FallbackOptions, lower_graph_tables, rewrite_recursive_cte,
};
use sqlly_intel::graph::translate::cypher::{CypherTarget, convert_cypher};
use sqlly_intel::graph::translate::parse_create_property_graphs;
use sqlly_lang::graph::{GraphDialect, PropertyGraph};
use sqlly_lang::sqlmodel::Dialect;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/graph_translate");

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{DIR}/{name}"))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .replace("\r\n", "\n")
}

fn db() -> Connection {
    let c = Connection::open_in_memory().expect("sqlite");
    c.execute_batch("ATTACH ':memory:' AS org; ATTACH ':memory:' AS social;")
        .expect("attach");
    c.execute_batch(&fixture("org.sql")).expect("org fixture");
    c.execute_batch(&fixture("social.sql"))
        .expect("social fixture");
    c
}

fn graphs() -> Vec<PropertyGraph> {
    let mut g = parse_create_property_graphs(&fixture("org_graph.sql"), Dialect::Postgres);
    g.extend(parse_create_property_graphs(
        &fixture("social_graph.sql"),
        Dialect::Postgres,
    ));
    g
}

fn rows(c: &Connection, sql: &str) -> Vec<Vec<String>> {
    let mut stmt = c
        .prepare(sql)
        .unwrap_or_else(|e| panic!("prepare failed: {e}\n{sql}"));
    let n = stmt.column_count();
    stmt.query_map([], |r| {
        (0..n)
            .map(|i| {
                let v: rusqlite::types::Value = r.get(i)?;
                Ok(match v {
                    rusqlite::types::Value::Integer(i) => i.to_string(),
                    rusqlite::types::Value::Text(t) => t,
                    other => format!("{other:?}"),
                })
            })
            .collect()
    })
    .expect("query")
    .collect::<Result<_, _>>()
    .expect("rows")
}

/// The demo's hand-written CTE, in SQLite spelling (string path, instr guard).
const ORG_CTE_SQLITE: &str = "WITH RECURSIVE chain AS (
    SELECT e.emp_id, e.name, e.title, e.dept, e.manager_id,
           1 AS depth,
           ',' || e.manager_id || ',' || e.emp_id || ',' AS path
    FROM org.employee AS e
    JOIN org.employee AS boss ON boss.emp_id = e.manager_id
    WHERE boss.name = 'Priya Nair'
    UNION ALL
    SELECT e.emp_id, e.name, e.title, e.dept, e.manager_id,
           c.depth + 1,
           c.path || e.emp_id || ','
    FROM org.employee AS e
    JOIN chain AS c ON e.manager_id = c.emp_id
    WHERE c.depth < 10
      AND instr(c.path, ',' || e.emp_id || ',') = 0
)
SELECT name, title, dept FROM chain ORDER BY name;";

#[test]
fn org_chart_round_trip_returns_the_same_18_people() {
    let c = db();
    let g = graphs();
    let expected = rows(&c, ORG_CTE_SQLITE);
    assert_eq!(expected.len(), 18);
    assert_eq!(expected[0][0], "Amara Obi");

    let pattern = rewrite_recursive_cte(ORG_CTE_SQLITE, &g, Dialect::Sqlite).expect("rewrite");
    assert!(
        pattern
            .sql
            .contains("<-[IS reports_to]-{1,10}(e IS employee)"),
        "{}",
        pattern.sql
    );
    let lowered = lower_graph_tables(
        &pattern.sql,
        &g,
        Dialect::Sqlite,
        FallbackOptions::default(),
    )
    .expect("lower");
    assert_eq!(rows(&c, &lowered.sql), expected, "{}", lowered.sql);

    // The demo's 6-line pattern, lowered directly.
    let direct = lower_graph_tables(
        &fixture("org_pattern.sql"),
        &g,
        Dialect::Sqlite,
        FallbackOptions::default(),
    )
    .expect("lower");
    assert_eq!(rows(&c, &direct.sql), expected, "{}", direct.sql);
}

#[test]
fn zero_minimum_includes_the_start_row() {
    let c = db();
    let sql = "SELECT name FROM GRAPH_TABLE (org.chart
  MATCH (root IS employee WHERE root.name = 'Hannah Cho')<-[IS reports_to]-{0,1}(e IS employee)
  COLUMNS (e.name)) ORDER BY name";
    let l =
        lower_graph_tables(sql, &graphs(), Dialect::Sqlite, FallbackOptions::default()).unwrap();
    let names: Vec<String> = rows(&c, &l.sql).into_iter().map(|r| r[0].clone()).collect();
    assert_eq!(names, vec!["Hannah Cho", "Olivia Grant", "Raj Iyer"]);
}

fn suggestions() -> Vec<Vec<String>> {
    [
        ("Ken", "4"),
        ("Barbara", "3"),
        ("Edsger", "2"),
        ("Claude", "1"),
        ("Dennis", "1"),
    ]
    .iter()
    .map(|(a, b)| vec![a.to_string(), b.to_string()])
    .collect()
}

#[test]
fn friend_of_friend_cypher_gives_the_demo_rows() {
    let c = db();
    let g = graphs();
    for source in ["fof.cypher", "fof_age.sql"] {
        let conv = convert_cypher(&fixture(source), CypherTarget::Pgq(GraphDialect::PgPgq), &g)
            .expect("convert");
        let lowered =
            lower_graph_tables(&conv.sql, &g, Dialect::Sqlite, FallbackOptions::default())
                .expect("lower");
        assert_eq!(
            rows(&c, &lowered.sql),
            suggestions(),
            "{source}:\n{}",
            lowered.sql
        );
    }
}
