use super::*;
use sqlly_lang::graph::model::sample_social_graph;

const PG: Host = Host::Sql(Dialect::Postgres);

/// Complete at the `▏` marker.
fn at(text: &str, host: Host, graphs: &[PropertyGraph]) -> Option<GraphCompletions> {
    let cursor = text.find('▏').expect("caret marker");
    let clean = text.replacen('▏', "", 1);
    complete_graph(&clean, cursor, GraphCompletionInput { graphs, host })
}

fn labels(text: &str) -> Vec<String> {
    labels_with(text, PG, &[sample_social_graph()])
}

fn labels_with(text: &str, host: Host, graphs: &[PropertyGraph]) -> Vec<String> {
    at(text, host, graphs)
        .unwrap_or_else(|| panic!("no graph context at {text}"))
        .items
        .into_iter()
        .map(|i| i.label)
        .collect()
}

fn gt(rest: &str) -> String {
    format!("SELECT * FROM GRAPH_TABLE (social MATCH {rest}")
}

#[test]
fn vertex_labels_after_is_and_colon() {
    assert_eq!(
        labels(&gt("(a IS ▏")),
        vec!["Company", "Person", "Post", "Tag"]
    );
    assert_eq!(labels(&gt("(a IS Co▏")), vec!["Company"]);
    assert_eq!(
        labels(&gt("(a:▏")),
        vec!["Company", "Person", "Post", "Tag"]
    );
    assert_eq!(labels(&gt("(a IS Person|▏")).len(), 4);
    let c = at(&gt("(a IS Pe▏"), PG, &[sample_social_graph()]).unwrap();
    assert_eq!(c.replace_start, gt("(a IS ").len());
    assert_eq!(c.items[0].kind, CompletionKind::Type);
    assert!(c.items[0].detail.starts_with("vertex label"));
}

#[test]
fn edge_labels_follow_the_endpoints() {
    // Only an edge from Person to Company.
    assert_eq!(
        labels(&gt("(a IS Person)-[e IS ▏]->(b IS Company)")),
        vec!["WorksAt"]
    );
    // Leftward edge into a Company: only WorksAt points at a Company.
    assert_eq!(labels(&gt("(c IS Company)<-[IS ▏")), vec!["WorksAt"]);
    // Rightward from Person, destination not typed yet.
    assert_eq!(
        labels(&gt("(a IS Person)-[IS ▏]->(b)")),
        vec!["Knows", "Likes", "WorksAt"]
    );
    // Direction not decided yet: both orientations.
    assert_eq!(labels(&gt("(t IS Tag)-[IS ▏")), vec!["Tagged"]);
    // A variable's label from elsewhere in the pattern counts.
    assert_eq!(labels(&gt("(p IS Post), (x)-[IS ▏]->(p)")), vec!["Likes"]);
    let c = at(
        &gt("(a IS Person)-[IS ▏]->(b IS Company)"),
        PG,
        &[sample_social_graph()],
    )
    .unwrap();
    assert_eq!(c.items[0].detail, "edge label · Person → Company");
    // Nothing fits: offer every edge label rather than nothing.
    assert_eq!(labels(&gt("(t IS Tag)-[IS ▏]->(c IS Company)")).len(), 4);
}

#[test]
fn vertex_labels_rank_by_fit() {
    let l = labels(&gt("(a IS Person)-[IS WorksAt]->(b IS ▏"));
    assert_eq!(l[0], "Company");
    assert_eq!(l.len(), 4);
}

#[test]
fn properties_of_pattern_variables() {
    let full = gt("(a IS Person)-[e IS Knows]->(b IS Person) COLUMNS (a.▏");
    assert_eq!(labels(&full), vec!["age", "id", "name"]);
    assert_eq!(
        labels(&gt(
            "(a IS Person)-[e IS Knows]->(b IS Person) COLUMNS (a.name, e.▏"
        )),
        vec!["since"]
    );
    assert_eq!(labels(&gt("(a IS Person WHERE a.n▏")), vec!["name"]);
    assert_eq!(
        labels(&gt("(a IS Person)-[e]->(b) WHERE b.▏")),
        // b is unlabelled: properties of every vertex label.
        vec!["age", "created_at", "id", "name", "title"]
    );
    // Not a pattern variable: SQL completion's job.
    assert!(
        at(
            &format!("{} COLUMNS (a.id)) g WHERE g.▏", gt("(a IS Person)")),
            PG,
            &[sample_social_graph()]
        )
        .is_none()
    );
}

#[test]
fn variables_and_keywords_in_graph_table() {
    let l = labels(&gt("(a IS Person)-[e IS Knows]->(b) COLUMNS (▏"));
    assert!(
        l.contains(&"a".to_string())
            && l.contains(&"e".to_string())
            && l.contains(&"b".to_string())
    );
    assert_eq!(labels("SELECT * FROM GRAPH_TABLE (▏"), vec!["social"]);
    assert_eq!(labels("SELECT * FROM GRAPH_TABLE (social ▏"), vec!["MATCH"]);
    assert!(labels(&gt("(a ▏")).contains(&"IS".to_string()));
    assert!(labels(&gt("(a IS Person) ▏")).contains(&"COLUMNS".to_string()));
}

#[test]
fn cypher_sites() {
    let age = "SELECT * FROM cypher('social', $$ MATCH (a:▏";
    assert_eq!(labels(age), vec!["Company", "Person", "Post", "Tag"]);
    assert_eq!(labels("SELECT * FROM cypher('▏"), vec!["social"]);
    let map = labels("SELECT * FROM cypher('social', $$ MATCH (a:Person {▏");
    assert_eq!(map, vec!["age", "id", "name"]);
    let c = at("MATCH (a:Person {▏", PG, &[sample_social_graph()]).unwrap();
    assert_eq!(c.items[0].insert_text, "age: ");
    // b has no label, but Knows only reaches a Person.
    let ret = labels("MATCH (a:Person)-[k:Knows]->(b) RETURN b.▏");
    assert_eq!(ret, vec!["age", "id", "name"]);
    let ret = labels("MATCH (a:Person)-[k]->(b) RETURN b.▏");
    assert_eq!(ret, vec!["age", "created_at", "id", "name", "title"]);
    let ret = labels("MATCH (a:Person)-[k:Knows]->(b) RETURN ▏");
    assert!(ret.contains(&"a".to_string()) && ret.contains(&"k".to_string()));
    let falkor = "GRAPH.QUERY social \"MATCH (a:Person)-[:▏";
    assert_eq!(
        labels_with(falkor, Host::Commands, &[sample_social_graph()]),
        vec!["Knows", "Likes", "WorksAt"]
    );
}

#[test]
fn script_defined_graphs_drive_completion() {
    let script = "CREATE PROPERTY GRAPH g VERTEX TABLES (artist KEY (id), album KEY (id)) EDGE TABLES (by_artist SOURCE KEY (artist_id) REFERENCES artist (id) DESTINATION KEY (id) REFERENCES album (id));\nSELECT * FROM GRAPH_TABLE (g MATCH (a IS artist)<-[IS ▏";
    // by_artist goes artist → album, so pointing into an artist… nothing
    // fits and every label is offered; the reverse fits exactly.
    assert_eq!(labels_with(script, PG, &[]), vec!["by_artist"]);
    let fwd = script.replace("(a IS artist)<-[IS ▏", "(a IS album)<-[IS ▏");
    assert_eq!(labels_with(&fwd, PG, &[]), vec!["by_artist"]);
    let names = labels_with(
        "CREATE PROPERTY GRAPH g VERTEX TABLES (a);\nSELECT * FROM GRAPH_TABLE (▏",
        PG,
        &[sample_social_graph()],
    );
    assert_eq!(names, vec!["g", "social"]);
}

#[test]
fn no_model_offers_labels_already_used() {
    let l = labels_with(&gt("(a IS Person)-[IS Knows]->(b IS ▏"), PG, &[]);
    assert_eq!(l, vec!["Person"]);
}

#[test]
fn sql_server_match_aliases() {
    let mut g = sample_social_graph();
    g.name = "graph".into();
    for v in &mut g.vertex_tables {
        v.labels[0].name = v.alias.clone();
    }
    for e in &mut g.edge_tables {
        e.labels[0].name = e.alias.clone();
    }
    let host = Host::Sql(Dialect::SqlServer);
    let sql = "SELECT 1 FROM person p, works_at w, knows k, company c WHERE MATCH(p-(▏";
    let c = at(sql, host, std::slice::from_ref(&g)).unwrap();
    let names: Vec<_> = c.items.iter().map(|i| i.label.as_str()).collect();
    assert_eq!(names, vec!["k", "w"]);
    let sql = "SELECT 1 FROM person p, works_at w, knows k, company c WHERE MATCH(p-(w)->▏";
    let names = labels_with(sql, host, std::slice::from_ref(&g));
    assert_eq!(names, vec!["c", "p"]);
}

#[test]
fn ddl_vertex_references() {
    let sql = "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id), company) EDGE TABLES (w SOURCE KEY (pid) REFERENCES ▏";
    assert_eq!(labels_with(sql, PG, &[]), vec!["company", "person"]);
    let sql =
        "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id), company) EDGE TABLES (w SOURCE ▏";
    assert_eq!(labels_with(sql, PG, &[]), vec!["company", "person"]);
    // Elsewhere in DDL: ordinary SQL completion (tables).
    assert!(at("CREATE PROPERTY GRAPH g VERTEX TABLES (▏", PG, &[]).is_none());
}

#[test]
fn outside_graph_text_is_none() {
    assert!(at("SELECT * FROM t WHERE a.▏", PG, &[sample_social_graph()]).is_none());
    assert!(at("SELECT 'MATCH (a:▏'", PG, &[sample_social_graph()]).is_none());
    // Inside a string within a pattern: graph context, nothing offered.
    let c = at(
        &gt("(a IS Person WHERE a.name = 'Co▏"),
        PG,
        &[sample_social_graph()],
    )
    .unwrap();
    assert!(c.items.is_empty());
}

#[test]
fn quoting_follows_the_syntax() {
    let mut g = sample_social_graph();
    g.vertex_tables[0].labels[0].name = "Big Person".into();
    let c = at(&gt("(a IS Big▏"), PG, std::slice::from_ref(&g)).unwrap();
    assert_eq!(c.items[0].insert_text, "\"Big Person\"");
    let c = at("MATCH (a:Big▏", PG, std::slice::from_ref(&g)).unwrap();
    assert_eq!(c.items[0].insert_text, "`Big Person`");
}

#[test]
fn every_prefix_is_safe() {
    let text = "SELECT * FROM GRAPH_TABLE (social MATCH ANY SHORTEST (a IS Person WHERE a.name = 'x')-[e IS Knows]->{1,3}(b IS Person|Company), (b)-[:Likes]->(p {title: 'é'}) WHERE a.id <> b.id COLUMNS (a.name, b.name)) g; SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:KNOWS*1..2]->(b) RETURN b $$) AS (b agtype)";
    let graphs = [sample_social_graph()];
    for c in 0..=text.len() {
        if text.is_char_boundary(c) {
            let _ = complete_graph(
                text,
                c,
                GraphCompletionInput {
                    graphs: &graphs,
                    host: PG,
                },
            );
            let _ = complete_graph(
                &text[..c],
                c,
                GraphCompletionInput {
                    graphs: &graphs,
                    host: PG,
                },
            );
        }
    }
}

/// The Chinook draft the FK generator writes: quoted PascalCase labels,
/// lower-case unquoted properties (the D2 demo's graph, trimmed).
const CHINOOK: &str = "CREATE PROPERTY GRAPH chinook_graph
  VERTEX TABLES (
    public.album KEY (album_id) LABEL \"Album\" PROPERTIES (album_id, title, artist_id),
    public.artist KEY (artist_id) LABEL \"Artist\" PROPERTIES (artist_id, name),
    public.genre KEY (genre_id) PROPERTIES (genre_id, name)
  )
  EDGE TABLES (
    public.album AS album_artist KEY (album_id)
      SOURCE KEY (album_id) REFERENCES album (album_id)
      DESTINATION KEY (artist_id) REFERENCES artist (artist_id)
      LABEL \"HasArtist\" NO PROPERTIES
  );";

/// The graph as the server's catalog reports it (names exactly as stored).
fn chinook_catalog() -> PropertyGraph {
    super::super::ddl::parse_graph_ddl_folded(CHINOOK, sqlly_lang::sqlmodel::IdentifierFold::Lower)
        .graph
}

fn insert_for(c: &GraphCompletions, label: &str) -> String {
    c.items
        .iter()
        .find(|i| i.label == label)
        .unwrap_or_else(|| panic!("no {label} in {:?}", c.items))
        .insert_text
        .clone()
}

fn chinook_query(rest: &str) -> String {
    format!("SELECT * FROM GRAPH_TABLE (chinook_graph MATCH {rest}")
}

#[test]
fn postgres_labels_that_would_fold_are_inserted_quoted() {
    // From the catalog (another tab, after the CREATE ran).
    let graphs = [chinook_catalog()];
    let c = at(&chinook_query("(ar IS ▏"), PG, &graphs).unwrap();
    assert_eq!(insert_for(&c, "Artist"), "\"Artist\"");
    assert_eq!(insert_for(&c, "Album"), "\"Album\"");
    // A default label is the lower-case table name: no quotes needed.
    assert_eq!(insert_for(&c, "genre"), "genre");
    let c = at(&chinook_query("(ar IS \"Artist\")<-[IS ▏"), PG, &graphs).unwrap();
    assert_eq!(insert_for(&c, "HasArtist"), "\"HasArtist\"");
    // Typed prefix still matches the catalog name.
    let c = at(&chinook_query("(ar IS Ar▏"), PG, &graphs).unwrap();
    assert_eq!(c.items[0].label, "Artist");
    assert_eq!(c.items[0].insert_text, "\"Artist\"");
    // Lower-case properties stay bare.
    let c = at(
        &chinook_query("(ar IS \"Artist\") COLUMNS (ar.▏"),
        PG,
        &graphs,
    )
    .unwrap();
    assert_eq!(insert_for(&c, "name"), "name");
}

#[test]
fn script_defined_labels_follow_how_the_script_spelled_them() {
    // Same buffer as the CREATE: quoted labels keep their case and need
    // quotes; an unquoted `LABEL Person` is stored as `person`.
    let script = format!("{CHINOOK}\n{}", chinook_query("(ar IS ▏"));
    let c = at(&script, PG, &[]).unwrap();
    assert_eq!(insert_for(&c, "Artist"), "\"Artist\"");
    let script = "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id) LABEL Person PROPERTIES (id, FullName));\nSELECT * FROM GRAPH_TABLE (g MATCH (p IS ▏";
    let c = at(script, PG, &[]).unwrap();
    assert_eq!(
        c.items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
        vec!["person"]
    );
    assert_eq!(c.items[0].insert_text, "person");
    let props = script.replace("(p IS ▏", "(p IS person) COLUMNS (p.▏");
    let c = at(&props, PG, &[]).unwrap();
    assert_eq!(insert_for(&c, "fullname"), "fullname");
}

#[test]
fn oracle_quotes_labels_that_are_not_upper_case() {
    let host = Host::Sql(Dialect::Oracle);
    let mut g = sample_social_graph();
    g.vertex_tables[0].labels[0].name = "PERSON".into();
    let c = at(&gt("(a IS ▏"), host, std::slice::from_ref(&g)).unwrap();
    assert_eq!(insert_for(&c, "PERSON"), "PERSON");
    assert_eq!(insert_for(&c, "Company"), "\"Company\"");
}

#[test]
fn cypher_labels_are_case_sensitive_and_stay_bare() {
    let c = at(
        "SELECT * FROM cypher('social', $$ MATCH (a:▏",
        PG,
        &[sample_social_graph()],
    )
    .unwrap();
    assert_eq!(insert_for(&c, "Person"), "Person");
}

#[test]
fn labels_already_used_are_inserted_as_written() {
    let l = at(&gt("(a IS \"Person\")-[IS Knows]->(b IS ▏"), PG, &[]).unwrap();
    assert_eq!(insert_for(&l, "Person"), "\"Person\"");
    let l = at(&gt("(a IS person)-[IS Knows]->(b IS ▏"), PG, &[]).unwrap();
    assert_eq!(insert_for(&l, "person"), "person");
}

#[test]
fn an_opened_quote_offers_labels_and_closes_it() {
    let graphs = [chinook_catalog()];
    // `IS "▏`: every label, written quoted from the opening quote.
    let text = chinook_query("(ar IS \"▏");
    let quote = text.find('▏').unwrap() - 1;
    let c = at(&text, PG, &graphs).unwrap();
    assert_eq!(c.replace_start, quote);
    let artist = c.items.iter().find(|i| i.label == "Artist").unwrap();
    assert_eq!(artist.insert_text, "\"Artist\"");
    assert_eq!(artist.replace_span, Some((quote, quote + 1)));
    // Lower-case names are quoted too: the user opened the quote.
    assert_eq!(insert_for(&c, "genre"), "\"genre\"");
    // `IS "Ar▏`: filtered by what is typed inside the quote.
    let text = chinook_query("(ar IS \"Ar▏");
    let c = at(&text, PG, &graphs).unwrap();
    assert_eq!(c.items[0].label, "Artist");
    assert_eq!(c.items[0].replace_span, Some((quote, quote + 3)));
    // Auto-paired closer (`"Ar▏"`) is replaced too, not doubled.
    let text = chinook_query("(ar IS \"Ar▏\")");
    let c = at(&text, PG, &graphs).unwrap();
    assert_eq!(c.items[0].insert_text, "\"Artist\"");
    assert_eq!(c.items[0].replace_span, Some((quote, quote + 4)));
    // Edge labels in brackets.
    let text = chinook_query("(ar IS \"Artist\")<-[IS \"▏\"]-");
    let c = at(&text, PG, &graphs).unwrap();
    assert_eq!(
        c.items.iter().map(|i| i.label.as_str()).collect::<Vec<_>>(),
        vec!["HasArtist"]
    );
    assert_eq!(c.items[0].insert_text, "\"HasArtist\"");
    // Properties after `ar."`.
    let text = chinook_query("(ar IS \"Artist\") COLUMNS (ar.\"na▏");
    let c = at(&text, PG, &graphs).unwrap();
    assert_eq!(c.items[0].label, "name");
    assert_eq!(c.items[0].insert_text, "\"name\"");
    // Cypher uses backticks.
    let c = at(
        "SELECT * FROM cypher('social', $$ MATCH (a:`Pe▏",
        PG,
        &[sample_social_graph()],
    )
    .unwrap();
    assert_eq!(c.items[0].insert_text, "`Person`");
}
