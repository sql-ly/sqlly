use super::*;
use crate::graph::dialect::PatternSyntax;

fn pgq(text: &str) -> String {
    render_pattern(
        &parse_ok(text, PatternSyntax::SqlPgq),
        PatternSyntax::SqlPgq,
    )
    .text
}

fn parse_ok(text: &str, syntax: PatternSyntax) -> GraphPattern {
    let p = parse_pattern(text, syntax);
    assert!(p.is_ok(), "{text:?} -> {:?}", p.errors);
    p.pattern
}

fn as_pgq(p: &GraphPattern) -> String {
    render_pattern(p, PatternSyntax::SqlPgq).text
}

#[test]
fn pgq_basic_chain() {
    let p = parse_ok(
        "(a IS Person)-[e IS Knows]->(b IS Person)",
        PatternSyntax::SqlPgq,
    );
    assert_eq!(p.paths.len(), 1);
    assert_eq!(p.paths[0].elements.len(), 3);
    let edges = p.edges();
    assert_eq!(edges[0].direction, EdgeDirection::Right);
    assert_eq!(
        edges[0].filler.label_expr().and_then(|l| l.single()),
        Some("Knows")
    );
    let vars: Vec<_> = p.variables().into_iter().map(|v| v.name).collect();
    assert_eq!(vars, vec!["a", "e", "b"]);
}

#[test]
fn three_front_ends_share_one_ast() {
    let pgq_text = "(a IS Person)-[e IS Knows]->(b IS Person)";
    let cypher = parse_ok("(a:Person)-[e:Knows]->(b:Person)", PatternSyntax::Cypher);
    let tsql = parse_sqlserver_match(
        "MATCH(a-(e)->b)",
        &[("a", "Person"), ("e", "Knows"), ("b", "Person")],
    );
    assert!(tsql.is_ok(), "{:?}", tsql.errors);
    assert_eq!(as_pgq(&cypher), pgq_text);
    assert_eq!(as_pgq(&tsql.pattern), pgq_text);
    assert_eq!(pgq(pgq_text), pgq_text);
}

#[test]
fn directions() {
    let cases = [
        ("(a)-[e]->(b)", EdgeDirection::Right),
        ("(a)<-[e]-(b)", EdgeDirection::Left),
        ("(a)-[e]-(b)", EdgeDirection::Any),
        ("(a)<-[e]->(b)", EdgeDirection::Any),
        ("(a)~[e]~(b)", EdgeDirection::Undirected),
        ("(a)->(b)", EdgeDirection::Right),
        ("(a)<-(b)", EdgeDirection::Left),
        ("(a)-(b)", EdgeDirection::Any),
        ("(a)<->(b)", EdgeDirection::Any),
        ("(a)~(b)", EdgeDirection::Undirected),
    ];
    for (text, dir) in cases {
        let p = parse_ok(text, PatternSyntax::SqlPgq);
        assert_eq!(p.edges()[0].direction, dir, "{text}");
        assert_eq!(p.vertices().len(), 2, "{text}");
    }
    let cypher = [
        ("(a)-->(b)", EdgeDirection::Right),
        ("(a)<--(b)", EdgeDirection::Left),
        ("(a)--(b)", EdgeDirection::Any),
        ("(a)-[:R]-(b)", EdgeDirection::Any),
    ];
    for (text, dir) in cypher {
        let p = parse_ok(text, PatternSyntax::Cypher);
        assert_eq!(p.edges()[0].direction, dir, "{text}");
    }
}

#[test]
fn hops_orient_left_edges() {
    let p = parse_ok(
        "(a IS Company)<-[w IS WorksAt]-(b IS Person)",
        PatternSyntax::SqlPgq,
    );
    let hops = p.hops();
    assert_eq!(hops.len(), 1);
    let (src, dst) = hops[0].oriented();
    let label = |v: Option<&VertexPattern>| {
        v.and_then(|v| v.filler.label_expr())
            .and_then(|l| l.single())
            .map(str::to_string)
    };
    assert_eq!(label(src).as_deref(), Some("Person"));
    assert_eq!(label(dst).as_deref(), Some("Company"));
}

#[test]
fn pgq_quantifiers() {
    let cases = [
        ("(a)-[e]->{1,3}(b)", 1, Some(3)),
        ("(a)-[e]->*(b)", 0, None),
        ("(a)-[e]->+(b)", 1, None),
        ("(a)-[e]->?(b)", 0, Some(1)),
        ("(a)-[e]->{2}(b)", 2, Some(2)),
        ("(a)-[e]->{,5}(b)", 0, Some(5)),
        ("(a)-[e]->{2,}(b)", 2, None),
    ];
    for (text, min, max) in cases {
        let p = parse_ok(text, PatternSyntax::SqlPgq);
        let q = p.edges()[0].quantifier.expect(text);
        assert_eq!((q.min, q.max), (min, max), "{text}");
    }
    assert!(parse_ok("(a)-[e]->+(b)", PatternSyntax::SqlPgq).has_unbounded_quantifier());
    assert!(!parse_ok("(a)-[e]->{1,2}(b)", PatternSyntax::SqlPgq).has_unbounded_quantifier());
    let bad = parse_pgq_pattern("(a)-[e]->{3,1}(b)");
    assert!(
        bad.errors
            .iter()
            .any(|e| e.kind == PatternErrorKind::BadQuantifier)
    );
}

#[test]
fn cypher_variable_length() {
    let cases = [
        ("(a)-[:R*]->(b)", 1, None),
        ("(a)-[:R*2]->(b)", 2, Some(2)),
        ("(a)-[r:R*1..3]->(b)", 1, Some(3)),
        ("(a)-[*..4]->(b)", 1, Some(4)),
        ("(a)-[*3..]->(b)", 3, None),
    ];
    for (text, min, max) in cases {
        let p = parse_ok(text, PatternSyntax::Cypher);
        let q = p.edges()[0].quantifier.expect(text);
        assert_eq!((q.min, q.max), (min, max), "{text}");
    }
    // Round-trip to Cypher keeps the range inside the brackets.
    let p = parse_ok("(a)-[r:R*1..3]->(b)", PatternSyntax::Cypher);
    assert_eq!(
        render_pattern(&p, PatternSyntax::Cypher).text,
        "(a)-[r:R*1..3]->(b)"
    );
    assert_eq!(as_pgq(&p), "(a)-[r IS R]->{1,3}(b)");
}

#[test]
fn label_expressions() {
    let p = parse_ok("(a IS Person|Company)", PatternSyntax::SqlPgq);
    let expr = p.vertices()[0].filler.label_expr().unwrap().clone();
    assert_eq!(expr.positive_names(), vec!["Person", "Company"]);
    assert_eq!(pgq("(a IS !Tag)"), "(a IS !Tag)");
    assert_eq!(pgq("(a IS %)"), "(a IS %)");
    assert_eq!(pgq("(a IS A & (B | C))"), "(a IS A & (B | C))");
    let c = parse_ok("(a:A:B)", PatternSyntax::Cypher);
    assert!(matches!(
        c.vertices()[0].filler.label_expr(),
        Some(LabelExpr::And(_))
    ));
    assert_eq!(render_pattern(&c, PatternSyntax::Cypher).text, "(a:A:B)");
    let c = parse_ok("(a:A|:B)", PatternSyntax::Cypher);
    assert!(matches!(
        c.vertices()[0].filler.label_expr(),
        Some(LabelExpr::Or(_))
    ));
    // DuckPGQ / PG19 also accept colon labels in SQL/PGQ.
    assert_eq!(
        pgq("(a:Person)-[e:Knows]->(b)"),
        "(a IS Person)-[e IS Knows]->(b)"
    );
}

#[test]
fn groups_and_alternation() {
    let p = parse_ok(
        "(a IS Person) ((x)-[e IS Knows]->(y)){1,3} (b)",
        PatternSyntax::SqlPgq,
    );
    let PathElement::Group(g) = &p.paths[0].elements[1] else {
        panic!("expected group: {:?}", p.paths[0].elements)
    };
    assert_eq!(g.quantifier.map(|q| (q.min, q.max)), Some((1, Some(3))));
    // Hops inside the group see the group's own vertices.
    assert_eq!(p.hops().len(), 1);

    let alt = parse_ok(
        "(a)-[e IS X]->(b) | (a)-[f IS Y]->(c)",
        PatternSyntax::SqlPgq,
    );
    let PathElement::Group(g) = &alt.paths[0].elements[0] else {
        panic!()
    };
    assert_eq!(g.alternatives.len(), 2);
    assert_eq!(as_pgq(&alt), "((a)-[e IS X]->(b) | (a)-[f IS Y]->(c))");
}

#[test]
fn search_prefixes_and_path_variables() {
    let p = parse_ok("p = ANY SHORTEST (a)-[e]->+(b)", PatternSyntax::SqlPgq);
    assert_eq!(p.paths[0].search, Some(PathSearch::AnyShortest));
    assert_eq!(p.paths[0].variable.as_ref().unwrap().name, "p");
    let p = parse_ok("ALL TRAIL PATHS (a)-[e]->(b)", PatternSyntax::SqlPgq);
    assert_eq!(p.paths[0].search, Some(PathSearch::All));
    assert_eq!(p.paths[0].mode, Some(PathMode::Trail));
    let p = parse_ok("SHORTEST 3 GROUPS (a)->(b)", PatternSyntax::SqlPgq);
    assert_eq!(p.paths[0].search, Some(PathSearch::ShortestKGroups(3)));
    let p = parse_ok("ANY 2 (a)->(b)", PatternSyntax::SqlPgq);
    assert_eq!(p.paths[0].search, Some(PathSearch::Any(2)));

    let c = parse_ok("p = shortestPath((a:P)-[*]-(b:P))", PatternSyntax::Cypher);
    assert_eq!(c.paths[0].search, Some(PathSearch::AnyShortest));
    assert_eq!(
        render_pattern(&c, PatternSyntax::Cypher).text,
        "p = shortestPath((a:P)-[*]-(b:P))"
    );
    assert_eq!(as_pgq(&c), "p = ANY SHORTEST (a IS P)-[]-+(b IS P)");
    let all = parse_ok("allShortestPaths((a)-[*]->(b))", PatternSyntax::Cypher);
    assert_eq!(all.paths[0].search, Some(PathSearch::AllShortest));
}

#[test]
fn where_clauses_and_end_offset() {
    let text = "(a IS Person WHERE a.age > 30)-[e IS Knows WHERE e.since < 2020]->(b) WHERE a.id <> b.id COLUMNS (a.name)";
    let parse = parse_pgq_pattern(text);
    assert!(parse.is_ok(), "{:?}", parse.errors);
    let p = &parse.pattern;
    assert_eq!(
        p.vertices()[0].filler.where_clause.as_ref().unwrap().text,
        "a.age > 30"
    );
    assert_eq!(
        p.edges()[0].filler.where_clause.as_ref().unwrap().text,
        "e.since < 2020"
    );
    assert_eq!(p.where_clause.as_ref().unwrap().text, "a.id <> b.id");
    assert_eq!(&text[parse.end..], "COLUMNS (a.name)");

    let cy = parse_cypher_pattern("(a:Person)-[:KNOWS]->(b) WHERE a.age > 3 RETURN b.name");
    assert!(cy.is_ok());
    assert_eq!(cy.pattern.where_clause.unwrap().text, "a.age > 3");
}

#[test]
fn pattern_ends_at_enclosing_paren() {
    // Inside GRAPH_TABLE( g MATCH … ) the caller hands us text up to the
    // closing paren of the call; the parser stops there.
    let text = "(a)-[e]->(b) )";
    let parse = parse_pgq_pattern(text);
    assert!(parse.is_ok());
    assert_eq!(&text[parse.end..], ")");
}

#[test]
fn cypher_property_maps() {
    let p = parse_ok(
        "(a:Person {name: 'Bob', age: 3})-[r:KNOWS {since: $year}]->(b)",
        PatternSyntax::Cypher,
    );
    let props = &p.vertices()[0].filler.properties;
    assert_eq!(props.len(), 2);
    assert_eq!(props[0].key.name, "name");
    assert_eq!(props[0].value.text, "'Bob'");
    assert_eq!(p.edges()[0].filler.properties[0].value.text, "$year");
    assert_eq!(
        as_pgq(&p),
        "(a IS Person WHERE a.name = 'Bob' AND a.age = 3)-[r IS KNOWS WHERE r.since = $year]->(b)"
    );
}

#[test]
fn multiple_paths() {
    let p = parse_ok(
        "(a IS Person)-[IS Knows]->(b), (b)-[IS WorksAt]->(c IS Company)",
        PatternSyntax::SqlPgq,
    );
    assert_eq!(p.paths.len(), 2);
    let vars = p.variables();
    // `b` declared twice is one variable with the union of labels.
    assert_eq!(vars.iter().filter(|v| v.name == "b").count(), 1);
}

#[test]
fn sqlserver_match_forms() {
    let aliases = [
        ("p1", "Person"),
        ("p2", "Person"),
        ("f", "friendOf"),
        ("l", "livesIn"),
        ("c", "City"),
    ];
    let r = parse_sqlserver_match("p1-(f)->p2<-(l)-c AND p2-(l)->c", &aliases);
    assert!(r.is_ok(), "{:?}", r.errors);
    assert_eq!(r.pattern.paths.len(), 2);
    assert_eq!(r.pattern.edges()[1].direction, EdgeDirection::Left);
    assert_eq!(
        render_pattern(&r.pattern, PatternSyntax::SqlServerMatch).text,
        "p1-(f)->p2<-(l)-c AND p2-(l)->c"
    );

    let sp = parse_sqlserver_match("MATCH(SHORTEST_PATH(p1(-(f)->p2)+))", &aliases);
    assert!(sp.is_ok(), "{:?}", sp.errors);
    assert_eq!(sp.pattern.paths[0].search, Some(PathSearch::AnyShortest));
    assert!(sp.pattern.has_unbounded_quantifier());
    assert_eq!(
        render_pattern(&sp.pattern, PatternSyntax::SqlServerMatch).text,
        "SHORTEST_PATH(p1(-(f)->p2)+)"
    );
    assert_eq!(
        as_pgq(&sp.pattern),
        "ANY SHORTEST (p1 IS Person)(-[f IS friendOf]->(p2 IS Person))+"
    );

    let bounded = parse_sqlserver_match("SHORTEST_PATH(p1(-(f)->p2){1,3})", &aliases);
    assert!(bounded.is_ok(), "{:?}", bounded.errors);
    assert!(!bounded.pattern.has_unbounded_quantifier());

    let right_anchor = parse_sqlserver_match("SHORTEST_PATH((p2<-(f)-)+p1)", &aliases);
    assert!(right_anchor.is_ok(), "{:?}", right_anchor.errors);

    let last = parse_sqlserver_match(
        "SHORTEST_PATH(p1(-(f)->p2)+) AND LAST_NODE(p2)-(l)->c",
        &aliases,
    );
    assert!(last.is_ok(), "{:?}", last.errors);
    assert_eq!(last.pattern.paths.len(), 2);

    let unknown = parse_sqlserver_match("p1-(zz)->p2", &aliases);
    assert!(
        unknown
            .errors
            .iter()
            .any(|e| e.kind == PatternErrorKind::UnknownAlias)
    );
    // No alias map: no labels, no alias errors.
    let bare = parse_sqlserver_match("x-(y)->z", &[]);
    assert!(bare.is_ok());
    assert!(bare.pattern.vertices()[0].filler.label.is_none());
}

#[test]
fn render_to_sqlserver_warns_on_unsupported() {
    let p = parse_ok("(a IS Person)-[IS Knows]-(b)", PatternSyntax::SqlPgq);
    let r = render_pattern(&p, PatternSyntax::SqlServerMatch);
    assert!(
        r.warnings
            .iter()
            .any(|w| matches!(w, RenderWarning::MissingVariable(_)))
    );
    assert!(
        r.warnings
            .iter()
            .any(|w| matches!(w, RenderWarning::DirectionNotSupported(_)))
    );
}

#[test]
fn errors_are_reported_with_partial_patterns() {
    let r = parse_pgq_pattern("(a IS Person");
    assert!(
        r.errors
            .iter()
            .any(|e| e.kind == PatternErrorKind::UnclosedVertex)
    );
    assert_eq!(r.pattern.vertices().len(), 1);

    let r = parse_pgq_pattern("(a)-[e IS Knows->(b)");
    assert!(!r.is_ok());
    assert_eq!(r.pattern.vertices().len(), 2, "{:?}", r.pattern);

    let r = parse_pgq_pattern("");
    assert_eq!(r.errors[0].kind, PatternErrorKind::EmptyPattern);

    let r = parse_pgq_pattern("(a) junk (b)");
    assert!(!r.is_ok());
}

#[test]
fn half_typed_label_slot_is_visible_to_completion() {
    // `(a IS |)`: the label slot exists with no expression yet.
    let text = "(a IS )";
    let r = parse_pgq_pattern(text);
    let v = r.pattern.vertices()[0];
    let slot = v.filler.label.as_ref().expect("slot");
    assert!(slot.expr.is_none());
    assert!(v.filler.inner_span.touches(6));
    assert!(matches!(
        r.pattern.element_at(6),
        Some(PathElement::Vertex(_))
    ));

    // `-[IS |]->` between two labelled vertices.
    let text = "(a IS Person)-[IS ]->(b IS Company)";
    let r = parse_pgq_pattern(text);
    let hops = r.pattern.hops();
    assert_eq!(hops.len(), 1);
    assert!(hops[0].edge.filler.label.as_ref().unwrap().expr.is_none());
    assert!(hops[0].source.is_some() && hops[0].destination.is_some());
}

#[test]
fn deep_nesting_does_not_overflow() {
    let text = "(".repeat(20_000);
    let r = parse_pgq_pattern(&text);
    assert!(
        r.errors
            .iter()
            .any(|e| e.kind == PatternErrorKind::NestingTooDeep)
    );
    let text = format!("(a IS {}A", "!".repeat(20_000));
    let _ = parse_pgq_pattern(&text);
    let text = format!("(a IS {}A", "(".repeat(20_000));
    let _ = parse_pgq_pattern(&text);
    let _ = parse_cypher_pattern(&"(".repeat(20_000));
    let _ = parse_sqlserver_match(&"(".repeat(20_000), &[]);
}

/// Every prefix of realistic patterns (what the parser sees while the user
/// types) parses without panicking and with in-bounds spans.
#[test]
fn every_prefix_parses() {
    let samples: [(&str, PatternSyntax); 6] = [
        (
            "p = ANY SHORTEST (a IS Person WHERE a.name = 'é')-[e IS Knows|Likes]->{1,3}(b IS !Tag) WHERE a.id <> b.id COLUMNS (a.name)",
            PatternSyntax::SqlPgq,
        ),
        (
            "((x)~[e]~(y) | (x)<-[f IS %]->(y))* (z)",
            PatternSyntax::SqlPgq,
        ),
        (
            "p = shortestPath((a:Person {name: \"Bob\"})-[r:KNOWS*1..3 WHERE r.w > 1]-(b:`Odd Label`)) WHERE a.x = 1 RETURN p",
            PatternSyntax::Cypher,
        ),
        ("(a)-->(b)<--(c)--(d) // c", PatternSyntax::Cypher),
        (
            "MATCH(SHORTEST_PATH(p1(-(f)->p2){1,3}) AND LAST_NODE(p2)<-([l])-c)",
            PatternSyntax::SqlServerMatch,
        ),
        ("/* x */ (a) -- y\n-[e]->(b)", PatternSyntax::SqlPgq),
    ];
    for (text, syntax) in samples {
        for (i, _) in text.char_indices().chain([(text.len(), ' ')]) {
            let prefix = &text[..i];
            let r = parse_pattern(prefix, syntax);
            assert!(r.end <= prefix.len(), "{prefix:?}");
            for e in &r.errors {
                assert!(e.span.end <= prefix.len(), "{prefix:?} {e:?}");
            }
            for v in r.pattern.vertices() {
                assert!(v.span.end <= prefix.len());
            }
        }
    }
}

mod fuzz {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(512))]

        #[test]
        fn arbitrary_text_never_panics(s in "[-<>~()\\[\\]{}|&!%*+?.,:=$ a-zA-Z0-9'\"`éIS]{0,64}") {
            for syntax in [PatternSyntax::SqlPgq, PatternSyntax::Cypher, PatternSyntax::SqlServerMatch] {
                let r = parse_pattern(&s, syntax);
                prop_assert!(r.end <= s.len());
                let _ = render_pattern(&r.pattern, PatternSyntax::SqlPgq);
                let _ = render_pattern(&r.pattern, PatternSyntax::Cypher);
                let _ = render_pattern(&r.pattern, PatternSyntax::SqlServerMatch);
            }
        }

        #[test]
        fn rendered_pgq_reparses_to_same_text(s in "[-<>()\\[\\]{}|*+?,: a-c0-3]{0,40}") {
            let r = parse_pgq_pattern(&s);
            if r.is_ok() {
                let once = render_pattern(&r.pattern, PatternSyntax::SqlPgq).text;
                let again = parse_pgq_pattern(&once);
                prop_assert!(again.is_ok(), "{once:?}: {:?}", again.errors);
                let twice = render_pattern(&again.pattern, PatternSyntax::SqlPgq).text;
                prop_assert_eq!(once, twice);
            }
        }
    }
}
