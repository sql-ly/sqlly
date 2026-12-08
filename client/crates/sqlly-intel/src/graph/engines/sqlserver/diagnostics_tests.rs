//! Each case below was run against SQL Server 2022 (16.0.4325, the
//! `sqlly-graph-mssql` container seeded with `sqlserver_social.sql`); the
//! comment names the server's answer.

use super::*;
use crate::graph::engines::sqlserver::fixture::demo_graph;

fn codes(sql: &str) -> Vec<Code> {
    diagnostics(sql, Some(&demo_graph()))
        .into_iter()
        .map(|d| d.code)
        .collect()
}

fn find(sql: &str, code: Code) -> SqlServerGraphDiagnostic {
    diagnostics(sql, Some(&demo_graph()))
        .into_iter()
        .find(|d| d.code == code)
        .unwrap_or_else(|| panic!("no {code:?} in {:?}", diagnostics(sql, Some(&demo_graph()))))
}

#[test]
fn clean_queries_have_no_diagnostics() {
    for sql in [
        "SELECT p1.name, f.since, p2.name FROM dbo.Person p1, dbo.friendOf f, dbo.Person p2 WHERE MATCH(p1-(f)->p2)",
        "SELECT p.name, c.name FROM Person p, livesIn l, City c, worksAt w, Company co WHERE MATCH(p-(l)->c AND p-(w)->co)",
        "SELECT c.name FROM City c, livesIn l, Person p WHERE MATCH(c<-(l)-p)",
        "SELECT p1.name, STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) AS friends FROM dbo.Person p1, dbo.friendOf FOR PATH f, dbo.Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2){1,3})) AND p1.name = 'Alice'",
        "SELECT p1.name, LAST_VALUE(p2.name) WITHIN GROUP (GRAPH PATH) AS lastn FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2, livesIn l, City c WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2){1,3}) AND LAST_NODE(p2)-(l)->c) AND p1.id = 1",
        "SELECT * FROM Customer",
    ] {
        assert_eq!(codes(sql), vec![], "{sql}");
    }
}

#[test]
fn or_and_not_are_13905() {
    // Msg 13905: A MATCH clause may not be directly combined with other
    // expressions using OR or NOT.
    let sql = "SELECT p1.name FROM Person p1, friendOf f, Person p2 WHERE NOT MATCH(p1-(f)->p2)";
    let d = find(sql, Code::MatchCombinedWithOrNot);
    assert_eq!(d.span.slice(sql), "NOT");
    assert_eq!(d.server_error(), Some(13905));
    assert_eq!(d.severity, Severity::Error);
}

#[test]
fn ansi_join_is_13920() {
    // Msg 13920: Identifier 'f' in a MATCH clause is used with a JOIN clause.
    let sql = "SELECT p1.name FROM Person p1 JOIN friendOf f ON 1=1 JOIN Person p2 ON 1=1 WHERE MATCH(p1-(f)->p2)";
    let d = find(sql, Code::MatchWithJoin);
    assert_eq!(d.span.slice(sql), "p1");
    assert_eq!(
        codes(sql)
            .iter()
            .filter(|c| **c == Code::MatchWithJoin)
            .count(),
        3
    );
}

#[test]
fn for_path_rules_13948_13949_13961() {
    // Msg 13949: marked as FOR PATH but not used in the recursive section.
    let sql = "SELECT p1.name FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(p1-(f)->p2)";
    assert_eq!(
        codes(sql)
            .iter()
            .filter(|c| **c == Code::ForPathUnused)
            .count(),
        2
    );
    // Msg 13948: must be marked as FOR PATH.
    let sql = "SELECT p1.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))";
    let d = find(sql, Code::MustBeForPath);
    assert_eq!(d.args, vec!["f".to_string()]);
    assert!(codes(sql).contains(&Code::UnboundedShortestPath));
    // Msg 13961: FOR PATH column in the select list.
    let sql = "SELECT p1.name, p2.name FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))";
    let d = find(sql, Code::ForPathColumnWithoutAggregate);
    assert_eq!(d.span.slice(sql), "p2.name");
}

#[test]
fn node_and_edge_positions_13901_13902() {
    // Msg 13902: 'f' is not an edge table.
    let sql = "SELECT p1.name FROM Person p1, Person f, Person p2 WHERE MATCH(p1-(f)->p2)";
    let d = find(sql, Code::NotAnEdgeTable);
    assert_eq!(d.args[0], "f");
    // Msg 13901: 'p2' is not a node table (a relational table).
    let sql = "SELECT p1.name FROM Person p1, friendOf f, Customer p2 WHERE MATCH(p1-(f)->p2)";
    let d = find(sql, Code::NotANodeTable);
    assert_eq!(d.span.slice(sql), "p2");
}

#[test]
fn edge_reuse_13903() {
    let sql =
        "SELECT p1.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p2-(f)->p1)";
    let d = find(sql, Code::EdgeReused);
    assert_eq!(d.server_error(), Some(13903));
    assert!(d.span.start > sql.find("p2-").unwrap());
}

#[test]
fn impossible_and_reversed_edges_are_warnings() {
    // The server runs this and returns 0 rows: livesIn is Person TO City.
    let sql = "SELECT p1.name FROM Person p1, livesIn l, Person p2 WHERE MATCH(p1-(l)->p2)";
    let d = find(sql, Code::ImpossibleEdge);
    assert_eq!(d.severity, Severity::Warning);
    assert_eq!(d.span.slice(sql), "-(l)->");
    assert!(d.message.contains("Person to City"), "{}", d.message);
    let sql = "SELECT c.name FROM City c, livesIn l, Person p WHERE MATCH(c-(l)->p)";
    let d = find(sql, Code::ReversedEdge);
    assert!(d.message.contains("flip"), "{}", d.message);
}

#[test]
fn unused_graph_table_is_a_cross_join() {
    // The server returns 42 rows instead of 14: City is cross joined.
    let sql =
        "SELECT p1.name FROM Person p1, friendOf f, Person p2, City c WHERE MATCH(p1-(f)->p2)";
    let d = find(sql, Code::UnusedGraphTable);
    assert_eq!(d.span.slice(sql), "c");
    assert!(d.message.contains("node table"));
}

#[test]
fn syntax_errors_and_unknown_alias() {
    let sql = "SELECT 1 FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f->p2)";
    assert!(
        codes(sql).iter().any(|c| matches!(c, Code::MatchSyntax(_))),
        "{:?}",
        codes(sql)
    );
    let sql = "SELECT 1 FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p3)";
    let d = find(sql, Code::UnknownAlias);
    assert_eq!(d.span.slice(sql), "p3");
    assert_eq!(d.args, vec!["p3".to_string()]);
}

#[test]
fn without_a_graph_only_graph_independent_checks_run() {
    let sql = "SELECT p1.name FROM Person p1, livesIn l, Person p2 WHERE NOT MATCH(p1-(l)->p2)";
    let d: Vec<Code> = diagnostics(sql, None).into_iter().map(|d| d.code).collect();
    assert_eq!(d, vec![Code::MatchCombinedWithOrNot]);
}

#[test]
fn ddl_checks() {
    let sql = "CREATE TABLE dbo.Person (id int PRIMARY KEY, name nvarchar(100)) AS NODE;\nCREATE TABLE dbo.Food (id int) AS NODES;\nCREATE TABLE dbo.likes (rating int, CONSTRAINT EC_likes CONNECTION (dbo.Person TO dbo.Food)) AS EDGE;\nCREATE TABLE dbo.knows AS EDGE;\nCREATE TABLE dbo.Plain (id int, CONSTRAINT c CONNECTION (Person TO Person));";
    let ds = diagnostics(sql, None);
    let got: Vec<Code> = ds.iter().map(|d| d.code).collect();
    assert!(got.contains(&Code::ExpectedNodeOrEdge), "{got:?}");
    let d = ds
        .iter()
        .find(|d| d.code == Code::ExpectedNodeOrEdge)
        .unwrap();
    assert_eq!(d.span.slice(sql), "NODES");
    let d = ds
        .iter()
        .find(|d| d.code == Code::EdgeWithoutConnection)
        .unwrap();
    assert_eq!(d.span.slice(sql), "dbo.knows");
    let d = ds
        .iter()
        .find(|d| d.code == Code::ConnectionOnNonEdge)
        .unwrap();
    assert_eq!(d.args, vec!["dbo.Plain".to_string()]);
    assert_eq!(
        got.iter()
            .filter(|c| **c == Code::EdgeWithoutConnection)
            .count(),
        1
    );
    // With the catalog, Food (never created as a node) is flagged.
    let d = diagnostics(sql, Some(&demo_graph()));
    let bad: Vec<&str> = d
        .iter()
        .filter(|d| d.code == Code::ConnectionUnknownNode)
        .map(|d| d.span.slice(sql))
        .collect();
    assert_eq!(bad, vec!["dbo.Food"]);
}

#[test]
fn ddl_alter_connection_and_script_graph() {
    // An edge created with no constraint, given one later in the script, is
    // fine; a MATCH later in the script sees the new tables.
    let sql = "CREATE TABLE Food (id int PRIMARY KEY) AS NODE;\nCREATE TABLE Eater (id int) AS NODE;\nCREATE TABLE likes AS EDGE;\nALTER TABLE likes ADD CONSTRAINT EC_likes CONNECTION (Eater TO Food);\nGO\nSELECT 1 FROM Food f, likes l, Eater e WHERE MATCH(f-(l)->e);";
    let ds = diagnostics(sql, None);
    let got: Vec<Code> = ds.iter().map(|d| d.code).collect();
    assert_eq!(got, vec![Code::ReversedEdge], "{ds:?}");
    let sql = "ALTER TABLE likes ADD CONSTRAINT EC CONNECTION (Eater Food)";
    let got: Vec<Code> = diagnostics(sql, None).into_iter().map(|d| d.code).collect();
    assert_eq!(got, vec![Code::ConnectionSyntax]);
}

#[test]
fn every_prefix_is_safe() {
    let sql = "SELECT p1.name, STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2){1,3}) AND LAST_NODE(p2)-(l)->c); CREATE TABLE e (a int, CONSTRAINT x CONNECTION (A TO B)) AS EDGE;";
    let g = demo_graph();
    for end in 0..=sql.len() {
        if sql.is_char_boundary(end) {
            let _ = diagnostics(&sql[..end], Some(&g));
        }
    }
}
