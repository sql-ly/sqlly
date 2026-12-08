use super::*;
use crate::graph::translate::parse_create_property_graphs;
use sqlly_lang::graph::model::sample_social_graph;
use sqlly_testkit::GoldenTest;

const DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/golden/graph_translate");

fn fixture(name: &str) -> String {
    std::fs::read_to_string(format!("{DIR}/{name}"))
        .unwrap_or_else(|e| panic!("read {name}: {e}"))
        .replace("\r\n", "\n")
}

fn social() -> Vec<PropertyGraph> {
    parse_create_property_graphs(&fixture("social_graph.sql"), Dialect::Postgres)
}

fn golden(actual: &str, name: &str) {
    let path = format!("{DIR}/{name}");
    assert!(
        GoldenTest::compare(actual, &path).unwrap_or(false),
        "golden {name} differs; got:\n{actual}\n(rerun with SQLLY_UPDATE_GOLDEN=1 to accept)"
    );
}

fn pg() -> CypherTarget {
    CypherTarget::Pgq(GraphDialect::PgPgq)
}

#[test]
fn friend_of_friend_converts_to_graph_table() {
    let c = convert_cypher(&fixture("fof.cypher"), pg(), &social()).unwrap();
    golden(&c.sql, "fof.pgq.sql");
    assert_eq!(c.graph.as_deref(), Some("social.network"));
    assert_eq!(c.source, CypherSource::Plain);
    assert!(
        c.notes
            .iter()
            .all(|n| n.severity != NoteSeverity::NotConverted),
        "{:?}",
        c.notes
    );
    // Labels resolved to the graph's spelling, node equality on the key,
    // the negative pattern as NOT EXISTS over the edge table.
    assert!(
        c.sql
            .contains("Person -> person, FOLLOWS -> follows (graph social.network)")
    );
    assert!(c.sql.contains("(me IS person WHERE me.name = 'Ada')"));
    assert!(c.sql.contains("WHERE fof.person_id <> me.person_id"));
    assert!(c.sql.contains(
        "NOT EXISTS (SELECT 1 FROM social.follows AS x WHERE x.follower_id = g.me_person_id AND x.followee_id = g.fof_person_id)"
    ));
    assert!(
        c.sql
            .contains("count(DISTINCT g.friend_person_id) AS mutuals")
    );
    assert!(c.sql.contains("GROUP BY g.fof_name"));
    assert!(c.sql.trim_end().ends_with("LIMIT 5;"));
}

#[test]
fn age_wrapper_unwraps_to_the_same_query_shape() {
    let c = convert_cypher(&fixture("fof_age.sql"), pg(), &social()).unwrap();
    golden(&c.sql, "fof_age.pgq.sql");
    assert_eq!(
        c.source,
        CypherSource::Age {
            graph: Some("social".into()),
            columns: vec!["suggestion".into(), "mutuals".into()]
        }
    );
    assert!(c.sql.contains("Converted from an Apache AGE cypher() call"));
    assert!(c.sql.contains(") AS w"));
    assert!(
        c.sql
            .contains("NOT EXISTS (SELECT 1 FROM social.follows AS x")
    );
}

#[test]
fn sql_server_target_uses_match_and_node_ids() {
    let cypher =
        "MATCH (me:Person {name: 'Ada'})-[:FOLLOWS]->(friend:Person)-[:FOLLOWS]->(fof:Person)
WHERE fof <> me AND NOT (me)-[:FOLLOWS]->(fof)
RETURN fof.name AS suggestion, count(DISTINCT friend) AS mutuals
ORDER BY mutuals DESC, suggestion
LIMIT 5";
    let c = convert_cypher(cypher, CypherTarget::SqlServerMatch, &[]).unwrap();
    golden(&c.sql, "fof.tsql.sql");
    assert!(c.sql.contains("SELECT TOP (5) fof.name AS suggestion"));
    assert!(c.sql.contains(
        "FROM Person AS me, FOLLOWS AS e1, Person AS friend, FOLLOWS AS e2, Person AS fof"
    ));
    assert!(c.sql.contains("MATCH(me-(e1)->friend-(e2)->fof)"));
    assert!(c.sql.contains("fof.$node_id <> me.$node_id"));
    assert!(
        c.sql
            .contains("x.$from_id = me.$node_id AND x.$to_id = fof.$node_id")
    );
}

#[test]
fn falkor_command_is_unwrapped() {
    let q = r#"GRAPH.QUERY social "MATCH (a:Person)-[:KNOWS]->(b:Person) WHERE a.name = \"Ann\" RETURN b.name""#;
    let c = convert_cypher(q, pg(), &[sample_social_graph()]).unwrap();
    assert_eq!(
        c.source,
        CypherSource::Falkor {
            graph: Some("social".into())
        }
    );
    assert!(c.sql.contains("GRAPH_TABLE (social"), "{}", c.sql);
    assert!(c.sql.contains("WHERE a.name = 'Ann'"), "{}", c.sql);
    assert!(c.sql.contains("g.b_name AS name"), "{}", c.sql);
}

#[test]
fn unsupported_clauses_are_named_not_guessed() {
    let q = "MATCH (a:Person) OPTIONAL MATCH (a)-[:KNOWS]->(b) RETURN a.name, b.name";
    let c = convert_cypher(q, pg(), &[sample_social_graph()]).unwrap();
    let nc: Vec<&TranslateNote> = c
        .notes
        .iter()
        .filter(|n| n.severity == NoteSeverity::NotConverted)
        .collect();
    assert!(
        nc.iter().any(|n| n.text.contains("OPTIONAL MATCH")),
        "{:?}",
        c.notes
    );
    assert!(c.sql.contains("-- NOT CONVERTED: OPTIONAL MATCH"));
    // b came only from the dropped clause; it is left as NULL, flagged.
    assert!(
        c.sql.contains("NULL AS name") || c.sql.contains("b.name"),
        "{}",
        c.sql
    );

    let regex = "MATCH (a:Person) WHERE a.name =~ 'A.*' RETURN a.name";
    let c = convert_cypher(
        regex,
        CypherTarget::Pgq(GraphDialect::OraclePgq),
        &[sample_social_graph()],
    )
    .unwrap();
    assert!(
        c.notes
            .iter()
            .any(|n| n.severity == NoteSeverity::NotConverted && n.text.contains("=~"))
    );
    let c = convert_cypher(regex, pg(), &[sample_social_graph()]).unwrap();
    assert!(c.sql.contains("a.name ~ '^(?:A.*)$'"), "{}", c.sql);
}

#[test]
fn variable_length_hops_become_quantifiers_with_a_fallback_hint() {
    let q =
        "MATCH (a:Person {name: 'Ann'})-[:KNOWS*1..3]->(b:Person) RETURN DISTINCT b.name AS name";
    let c = convert_cypher(q, pg(), &[sample_social_graph()]).unwrap();
    assert!(
        c.sql.contains("-[IS Knows]->{1,3}(b IS Person)"),
        "{}",
        c.sql
    );
    assert!(
        c.sql.contains("SELECT DISTINCT g.b_name AS name"),
        "{}",
        c.sql
    );
    assert!(c.notes.iter().any(|n| n.key == "quantifier_fallback"));
    // Oracle runs quantifiers natively: no hint.
    let c = convert_cypher(
        q,
        CypherTarget::Pgq(GraphDialect::OraclePgq),
        &[sample_social_graph()],
    )
    .unwrap();
    assert!(!c.notes.iter().any(|n| n.key == "quantifier_fallback"));
    assert!(
        c.sql.contains("\n) g;"),
        "Oracle has no AS before table aliases: {}",
        c.sql
    );
}

#[test]
fn expressions_translate() {
    let g = [sample_social_graph()];
    let q = "MATCH (a:Person)-[k:KNOWS]->(b:Person)
WHERE a.name STARTS WITH 'A_' AND b.name CONTAINS $frag AND k.since >= 2020 AND a.age IN [30, 40] AND b.age IS NOT NULL
RETURN toUpper(a.name) AS who, type(k) AS rel, id(b) AS bid, b.age + 1 AS next_age
ORDER BY who
SKIP 10 LIMIT 20";
    let c = convert_cypher(q, pg(), &g).unwrap();
    golden(&c.sql, "expressions.pgq.sql");
    assert!(
        c.sql.contains("a.name LIKE 'A\\_%' ESCAPE '\\'"),
        "{}",
        c.sql
    );
    assert!(
        c.sql.contains("b.name LIKE '%' || :frag || '%'"),
        "{}",
        c.sql
    );
    assert!(c.sql.contains("a.age IN (30, 40)"), "{}", c.sql);
    assert!(c.sql.contains("upper(g.a_name) AS who"), "{}", c.sql);
    assert!(c.sql.contains("'Knows' AS rel"), "{}", c.sql);
    assert!(c.sql.contains("LIMIT 20\nOFFSET 10"), "{}", c.sql);
}

#[test]
fn without_a_graph_labels_stay_and_the_name_is_flagged() {
    let c = convert_cypher("MATCH (n:Thing) RETURN n.name", pg(), &[]).unwrap();
    assert!(c.sql.contains("GRAPH_TABLE (my_graph"));
    assert!(c.notes.iter().any(|n| n.key == "no_graph"));
    assert!(c.sql.contains("(n IS Thing)"));
}

#[test]
fn bare_nodes_return_their_properties() {
    let c = convert_cypher(
        "MATCH (p:Person) RETURN p LIMIT 3",
        pg(),
        &[sample_social_graph()],
    )
    .unwrap();
    assert!(c.sql.contains("g.p_name AS p_name"), "{}", c.sql);
    assert!(c.sql.contains("g.p_age AS p_age"), "{}", c.sql);
}

#[test]
fn errors_are_typed() {
    assert_eq!(
        convert_cypher("SELECT 1", pg(), &[]).unwrap_err(),
        CypherError::NotCypher
    );
    assert_eq!(
        convert_cypher("MATCH (a) WHERE a.x = 1", pg(), &[]).unwrap_err(),
        CypherError::NoReturn
    );
    assert!(matches!(
        convert_cypher("MATCH (a)<>(b) RETURN a", pg(), &[]).unwrap_err(),
        CypherError::Pattern(_)
    ));
    assert_eq!(CypherError::NoReturn.key(), "no_return");
}

#[test]
fn detection() {
    assert!(looks_like_cypher("  // c\nMATCH (a) RETURN a"));
    assert!(looks_like_cypher("GRAPH.QUERY g \"MATCH (a) RETURN a\""));
    assert!(looks_like_cypher(&fixture("fof_age.sql")));
    assert!(!looks_like_cypher("SELECT * FROM matches"));
    assert!(!looks_like_cypher("matched_rows"));
}

#[test]
fn never_panics_on_prefixes() {
    let text = fixture("fof_age.sql");
    let graphs = social();
    for cut in 0..text.len() {
        if text.is_char_boundary(cut) {
            let _ = convert_cypher(&text[..cut], pg(), &graphs);
            let _ = convert_cypher(&text[..cut], CypherTarget::SqlServerMatch, &graphs);
        }
    }
    let plain = fixture("fof.cypher");
    for cut in 0..plain.len() {
        if plain.is_char_boundary(cut) {
            let _ = convert_cypher(&plain[..cut], pg(), &graphs);
        }
    }
}

#[test]
fn unclosed_or_empty_where_patterns_never_panic() {
    // A pattern predicate whose next vertex never closes indexed one past
    // the token list; `EXISTS {}` sliced a backwards range.
    let graphs = social();
    for q in [
        "MATCH (a:Person) WHERE (a)-[:Knows]->(b RETURN a",
        "MATCH (a:Person) WHERE (a)-[:Knows]->( RETURN a",
        "MATCH (a:Person) WHERE EXISTS {} RETURN a",
        "MATCH (a:Person) WHERE EXISTS { MATCH } RETURN a",
    ] {
        for t in [pg(), CypherTarget::SqlServerMatch] {
            let _ = convert_cypher(q, t, &graphs);
        }
    }
}
