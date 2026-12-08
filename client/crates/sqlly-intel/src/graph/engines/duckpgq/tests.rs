//! Hermetic tests. Catalog rows and result shapes are copied from DuckDB
//! 2.0.1 with duckpgq `7e300af593` (2026-12-03), so the parsers are checked
//! against what the engine really returns.

use super::catalog::{COLUMNS_ID, GRAPHS_ID, KEYS_ID, list_cell, parse_graphs};
use super::check::{
    GAP_COUNTS_ID, GAP_TABLES_ID, IssueKind, QuantifiedUse, check_statement, column_items,
    gap_counts_query, gap_tables_query, graph_table_calls, parse_gap_counts, parse_gap_tables,
    quantified_uses,
};
use super::paths::{
    PATH_EDGES_COLUMN, PATH_VERTICES_COLUMN, ShortestPathRequest, detect_rowid_paths,
    flatten_element_structs, path_prefix, shortest_path_query, user_result_graph,
};
use super::session::{
    ACTIVATE_GRAMMAR_SQL, DuckPgqProbe, INSTALL_SQL, LOAD_SQL, PROBE_ID, SetupHint,
    is_graph_parse_failure, parse_probe, plan_session_setup, scan_script,
};
use super::stats::{SUMMARY_ID, parse_pagerank, parse_summary, summary_query};
use super::*;
use crate::graph::catalog::CatalogResult;
use crate::graph::registry::graph_engine;
use crate::graph::sqlgen::{ExpandDirection, ExpandRequest, GraphSqlGen, StatsKind};
use serde_json::json;
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::GraphFeature;
use sqlly_lang::graph::model::sample_social_graph;

fn cols(names: &[&str]) -> Vec<ResultColumn> {
    names
        .iter()
        .map(|n| ResultColumn {
            name: n.to_string(),
            data_type: String::new(),
            nullable: true,
        })
        .collect()
}

fn s(v: &str) -> CellValue {
    CellValue::String(v.to_string())
}

fn n(v: i64) -> CellValue {
    CellValue::I64(v)
}

const NULL: CellValue = CellValue::Null;

const INTERNAL_COLUMNS: &[&str] = &[
    "property_graph",
    "table_name",
    "label",
    "is_vertex_table",
    "source_table",
    "source_pk",
    "source_fk",
    "destination_table",
    "destination_pk",
    "destination_fk",
    "discriminator",
    "sub_labels",
    "catalog",
    "schema",
    "source_catalog",
    "source_schema",
    "destination_catalog",
    "destination_schema",
    "properties",
    "column_aliases",
    "graph_catalog",
    "graph_schema",
    "verified",
];

fn vertex_row(graph: &str, table: &str, label: &str, props: &str) -> Vec<CellValue> {
    vec![
        s(graph),
        s(table),
        s(label),
        CellValue::Bool(true),
        NULL,
        NULL,
        NULL,
        NULL,
        NULL,
        NULL,
        NULL,
        NULL,
        s(""),
        s(""),
        NULL,
        NULL,
        NULL,
        NULL,
        s(props),
        s(props),
        s("memory"),
        s("main"),
        CellValue::Bool(true),
    ]
}

#[allow(clippy::too_many_arguments)]
fn edge_row(
    graph: &str,
    table: &str,
    label: &str,
    src: &str,
    src_pk: &str,
    src_fk: &str,
    dst: &str,
    dst_pk: &str,
    dst_fk: &str,
    props: &str,
) -> Vec<CellValue> {
    vec![
        s(graph),
        s(table),
        s(label),
        CellValue::Bool(false),
        s(src),
        s(src_pk),
        s(src_fk),
        s(dst),
        s(dst_pk),
        s(dst_fk),
        NULL,
        NULL,
        s(""),
        s(""),
        s(""),
        s(""),
        s(""),
        s(""),
        s(props),
        s(props),
        s("memory"),
        s("main"),
        CellValue::Bool(true),
    ]
}

/// `__duckpgq_internal` after the social graph of the module docs:
/// `VERTEX TABLES (Person, City LABEL Place) EDGE TABLES (knows … LABEL
/// Knows, lives … LABEL LivesIn)`.
fn social_internal_rows() -> Vec<Vec<CellValue>> {
    vec![
        vertex_row("social", "Person", "Person", r#"["age","id","name"]"#),
        vertex_row("social", "City", "Place", r#"["id","name"]"#),
        edge_row(
            "social",
            "knows",
            "Knows",
            "Person",
            r#"["id"]"#,
            r#"["src"]"#,
            "Person",
            r#"["id"]"#,
            r#"["dst"]"#,
            r#"["dst","id","since","src"]"#,
        ),
        edge_row(
            "social",
            "lives",
            "LivesIn",
            "Person",
            r#"["id"]"#,
            r#"["person_id"]"#,
            "City",
            r#"["id"]"#,
            r#"["city_id"]"#,
            r#"["city_id","person_id"]"#,
        ),
    ]
}

fn column_rows() -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let c = cols(&[
        "schema_name",
        "table_name",
        "column_name",
        "data_type",
        "column_index",
    ]);
    let r = |t: &str, col: &str, ty: &str, i: i64| vec![s("main"), s(t), s(col), s(ty), n(i)];
    (
        c,
        vec![
            r("City", "id", "BIGINT", 1),
            r("City", "name", "VARCHAR", 2),
            r("knows", "id", "BIGINT", 1),
            r("knows", "src", "BIGINT", 2),
            r("knows", "dst", "BIGINT", 3),
            r("knows", "since", "INTEGER", 4),
            r("lives", "person_id", "BIGINT", 1),
            r("lives", "city_id", "BIGINT", 2),
            r("Person", "id", "BIGINT", 1),
            r("Person", "name", "VARCHAR", 2),
            r("Person", "age", "INTEGER", 3),
        ],
    )
}

fn key_rows() -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    (
        cols(&["schema_name", "table_name", "constraint_column_names"]),
        vec![
            vec![s("main"), s("Person"), s(r#"["id"]"#)],
            vec![s("main"), s("City"), s(r#"["id"]"#)],
        ],
    )
}

fn social_graphs() -> Vec<sqlly_lang::graph::PropertyGraph> {
    let gc = cols(INTERNAL_COLUMNS);
    let gr = social_internal_rows();
    let (cc, cr) = column_rows();
    let (kc, kr) = key_rows();
    let results = [
        CatalogResult {
            id: GRAPHS_ID,
            columns: &gc,
            rows: &gr,
        },
        CatalogResult {
            id: COLUMNS_ID,
            columns: &cc,
            rows: &cr,
        },
        CatalogResult {
            id: KEYS_ID,
            columns: &kc,
            rows: &kr,
        },
    ];
    parse_graphs(&results).expect("parses")
}

// ---- session ---------------------------------------------------------------

fn probe_result(row: Vec<CellValue>) -> DuckPgqProbe {
    let c = cols(&[
        "server_version",
        "extensions",
        "duckpgq_installed",
        "duckpgq_loaded",
        "has_graph_catalog",
    ]);
    let rows = vec![row];
    parse_probe(&[CatalogResult {
        id: PROBE_ID,
        columns: &c,
        rows: &rows,
    }])
    .unwrap()
}

#[test]
fn probe_parses_real_row_and_resolves_profile() {
    // Exactly what DuckDB 2.0.1 returned before LOAD duckpgq.
    let p = probe_result(vec![
        s("v2.0.1"),
        s("core_functions,icu,json,parquet"),
        CellValue::Bool(true),
        CellValue::Bool(false),
        CellValue::Bool(false),
    ]);
    assert_eq!(p.major, Some(2));
    assert!(p.installed && !p.loaded && !p.has_graph_catalog);
    assert!(p.needs_grammar_activation());
    assert_eq!(p.extensions.len(), 4);
    let profile = p.profile(true);
    assert_eq!(profile.primary(), Some(GraphDialect::DuckPgq));
    assert!(profile.supports(GraphFeature::PathView));
    // An App Store build cannot load it: CTE fallback only.
    let locked = p.profile(false);
    assert_eq!(locked.primary(), None);
    assert!(locked.cte_fallback);
}

#[test]
fn probe_query_is_registered_for_duckpgq() {
    let e = graph_engine(GraphTarget::Native(GraphDialect::DuckPgq));
    let q = e.probe_queries();
    assert_eq!(q.len(), 1);
    assert_eq!(q[0].id, PROBE_ID);
    assert!(q[0].text.contains("__duckpgq_internal"));
    assert!(q[0].text.contains("duckpgq_installed"));
}

#[test]
fn script_scan_finds_graph_syntax_only_in_code() {
    assert!(!scan_script("select 1").any());
    assert!(!scan_script("select 'create property graph g' -- graph_table(\n").any());
    assert!(scan_script("CREATE PROPERTY GRAPH g VERTEX TABLES (p)").uses_graph_syntax);
    assert!(scan_script("create or replace property graph g vertex tables (p)").uses_graph_syntax);
    assert!(scan_script("drop property graph if exists g").uses_graph_syntax);
    assert!(scan_script("FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id))").uses_graph_syntax);
    assert!(
        scan_script("select * from graph table (g match (a) columns (a.id))").uses_graph_syntax
    );
    assert!(scan_script("FROM pagerank(g, Person, Knows)").uses_graph_syntax);
    assert!(!scan_script("select pagerank from scores").uses_graph_syntax);
    let u = scan_script("INSTALL duckpgq FROM community; LOAD duckpgq;");
    assert!(u.installs && u.loads && !u.uses_graph_syntax);
    // A table called graph is not graph syntax.
    assert!(!scan_script("select * from graph").any());
}

fn probe(installed: bool, loaded: bool, major: u32) -> DuckPgqProbe {
    DuckPgqProbe {
        server_version: Some(format!("v{major}.0.1")),
        major: Some(major),
        installed,
        loaded,
        ..DuckPgqProbe::default()
    }
}

#[test]
fn setup_plan_loads_and_activates_grammar() {
    let graph = scan_script("FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id))");
    let plan = plan_session_setup(graph, &probe(true, false, 2), true);
    assert_eq!(plan.statements, vec![LOAD_SQL, ACTIVATE_GRAMMAR_SQL]);
    assert_eq!(plan.hint, None);
    // Already loaded: grammar only (idempotent, cheap).
    let plan = plan_session_setup(graph, &probe(true, true, 2), true);
    assert_eq!(plan.statements, vec![ACTIVATE_GRAMMAR_SQL]);
    // DuckDB 1.x: parser extensions, no grammar setting.
    let plan = plan_session_setup(graph, &probe(true, false, 1), true);
    assert_eq!(plan.statements, vec![LOAD_SQL]);
    // Not installed: nothing to run, a hint for the parse error.
    let plan = plan_session_setup(graph, &probe(false, false, 2), true);
    assert!(plan.statements.is_empty());
    assert_eq!(plan.hint, Some(SetupHint::NotInstalled));
    // The script installs it itself: do that first so its graph SQL parses.
    let installs = scan_script(
        "INSTALL duckpgq FROM community; LOAD duckpgq; CREATE PROPERTY GRAPH g VERTEX TABLES (p)",
    );
    let plan = plan_session_setup(installs, &probe(false, false, 2), true);
    assert_eq!(
        plan.statements,
        vec![INSTALL_SQL, LOAD_SQL, ACTIVATE_GRAMMAR_SQL]
    );
    // Extension loading forbidden.
    let plan = plan_session_setup(graph, &probe(true, false, 2), false);
    assert!(plan.statements.is_empty());
    assert_eq!(plan.hint, Some(SetupHint::LoadingNotAllowed));
    // Unrelated scripts cost nothing.
    let plan = plan_session_setup(scan_script("select 1"), &probe(true, false, 2), true);
    assert_eq!(plan, Default::default());
}

#[test]
fn parse_failure_detection() {
    assert!(is_graph_parse_failure(
        "Parser Error: syntax error at or near \"PROPERTY\""
    ));
    assert!(is_graph_parse_failure(
        "Binder Error: Property p is never registered!"
    ));
    assert!(is_graph_parse_failure(
        "Not implemented Error: ALL SHORTEST has not been implemented yet."
    ));
    assert!(!is_graph_parse_failure("Constraint Error: duplicate key"));
}

// ---- catalog ---------------------------------------------------------------

#[test]
fn catalog_rows_become_the_social_graph() {
    let graphs = social_graphs();
    assert_eq!(graphs.len(), 1);
    let g = &graphs[0];
    assert_eq!(g.name, "social");
    assert_eq!(g.schema, None);
    assert_eq!(g.dialect, Some(GraphDialect::DuckPgq));
    assert_eq!(g.vertex_labels(), vec!["Person", "Place"]);
    assert_eq!(g.edge_labels(), vec!["Knows", "LivesIn"]);
    let person = g.vertex("person").unwrap();
    assert_eq!(person.key, vec!["id"]);
    let props: Vec<(&str, Option<&str>)> = person.labels[0]
        .properties
        .iter()
        .map(|p| (p.name.as_str(), p.data_type.as_deref()))
        .collect();
    assert_eq!(
        props,
        vec![
            ("age", Some("INTEGER")),
            ("id", Some("BIGINT")),
            ("name", Some("VARCHAR"))
        ]
    );
    let lives = g.edge("lives").unwrap();
    let c = &lives.connections[0];
    assert_eq!(c.source.vertex, "Person");
    assert_eq!(c.source.edge_columns, vec!["person_id"]);
    assert_eq!(c.destination.vertex, "City");
    assert_eq!(c.destination.vertex_columns, vec!["id"]);
    assert!(lives.key.is_empty());
    assert!(g.validate().is_empty(), "{:?}", g.validate());
    // IntelliSense (2) reads these through the shared model.
    assert_eq!(
        g.edge_labels_between(Some("Person"), Some("Place")),
        vec!["LivesIn"]
    );
    assert_eq!(
        g.edge_labels_between(Some("Person"), Some("Person")),
        vec!["Knows"]
    );
}

#[test]
fn catalog_without_keys_falls_back_to_referenced_columns() {
    let gc = cols(INTERNAL_COLUMNS);
    let gr = social_internal_rows();
    let graphs = parse_graphs(&[CatalogResult {
        id: GRAPHS_ID,
        columns: &gc,
        rows: &gr,
    }])
    .unwrap();
    let g = &graphs[0];
    assert_eq!(g.vertex("Person").unwrap().key, vec!["id"]);
    assert_eq!(g.vertex("City").unwrap().key, vec!["id"]);
}

#[test]
fn catalog_handles_schemas_no_properties_and_missing_table() {
    // `CREATE PROPERTY GRAPH soc.gb VERTEX TABLES (soc.person NO PROPERTIES LABEL Human)`.
    let gc = cols(INTERNAL_COLUMNS);
    let mut row = vertex_row("gb", "person", "Human", "[]");
    row[13] = s("soc");
    row[21] = s("soc");
    let rows = vec![row];
    let graphs = parse_graphs(&[CatalogResult {
        id: GRAPHS_ID,
        columns: &gc,
        rows: &rows,
    }])
    .unwrap();
    assert_eq!(graphs[0].schema.as_deref(), Some("soc"));
    let v = &graphs[0].vertex_tables[0];
    assert_eq!(v.table.schema.as_deref(), Some("soc"));
    assert!(v.labels[0].properties.is_empty());
    // No catalog table yet: no graphs, no error.
    assert!(parse_graphs(&[]).unwrap().is_empty());
    // A catalog without the key columns is malformed.
    let bad = cols(&["x"]);
    assert!(
        parse_graphs(&[CatalogResult {
            id: GRAPHS_ID,
            columns: &bad,
            rows: &[],
        }])
        .is_err()
    );
}

#[test]
fn list_cells_accept_json_and_duckdb_text() {
    assert_eq!(list_cell(Some(&s(r#"["a","b"]"#))), vec!["a", "b"]);
    assert_eq!(list_cell(Some(&s("[a, b]"))), vec!["a", "b"]);
    assert!(list_cell(Some(&s("[]"))).is_empty());
    assert!(list_cell(Some(&NULL)).is_empty());
    assert!(list_cell(None).is_empty());
}

// ---- DDL -------------------------------------------------------------------

#[test]
fn ddl_uses_duckpgq_order_and_round_trips_the_catalog() {
    let g = &social_graphs()[0];
    let ddl = DuckPgqGraph.create_graph_ddl(g).unwrap();
    let expected = "CREATE PROPERTY GRAPH social
  VERTEX TABLES (
    Person PROPERTIES (age, id, name) LABEL Person,
    City PROPERTIES (id, name) LABEL Place
  )
  EDGE TABLES (
    knows
      SOURCE KEY (src) REFERENCES Person (id)
      DESTINATION KEY (dst) REFERENCES Person (id)
      PROPERTIES (dst, id, since, src) LABEL Knows,
    lives
      SOURCE KEY (person_id) REFERENCES Person (id)
      DESTINATION KEY (city_id) REFERENCES City (id)
      PROPERTIES (city_id, person_id) LABEL LivesIn
  )";
    assert_eq!(ddl, expected);
    assert!(
        !ddl.contains(" KEY (id)"),
        "DuckPGQ has no element KEY clause"
    );
    // The generated DDL passes the DuckPGQ checker.
    assert!(
        check_statement(&ddl).is_empty(),
        "{:?}",
        check_statement(&ddl)
    );
}

#[test]
fn ddl_rejects_what_duckpgq_cannot_express() {
    let mut g = sample_social_graph();
    g.vertex_tables[0]
        .labels
        .push(sqlly_lang::graph::LabelDef::new("Human", &["name"]));
    assert!(DuckPgqGraph.create_graph_ddl(&g).is_err());
    let mut g = sample_social_graph();
    g.vertex_tables[0].labels[0].properties[1].expression = Some("upper(name)".to_string());
    assert!(DuckPgqGraph.create_graph_ddl(&g).is_err());
    // Plain sample graph works, keyword-named columns are quoted.
    let mut g = sample_social_graph();
    g.edge_tables[2].labels[0].properties[0].name = "label".to_string();
    let ddl = DuckPgqGraph.create_graph_ddl(&g).unwrap();
    assert!(ddl.contains("PROPERTIES (\"label\") LABEL Likes"), "{ddl}");
    assert!(ddl.contains("tagged\n      SOURCE KEY (post_id) REFERENCES post (id)"));
    assert!(ddl.contains("NO PROPERTIES LABEL Tagged"));
    assert_eq!(
        DuckPgqGraph.drop_graph_ddl(&g).unwrap(),
        "DROP PROPERTY GRAPH social"
    );
}

#[test]
fn identifiers_quote_only_when_needed() {
    assert_eq!(quote_ident("Person"), "Person");
    assert_eq!(quote_ident("person_id"), "person_id");
    assert_eq!(quote_ident("select"), "\"select\"");
    assert_eq!(quote_ident("label"), "\"label\"");
    assert_eq!(quote_ident("two words"), "\"two words\"");
    assert_eq!(quote_ident("a\"b"), "\"a\"\"b\"");
}

// ---- checks ----------------------------------------------------------------

fn kinds(sql: &str) -> Vec<IssueKind> {
    check_statement(sql).into_iter().map(|i| i.kind).collect()
}

#[test]
fn ddl_checks_match_what_duckpgq_rejects() {
    // Each of these failed on DuckDB 2.0.1 + duckpgq with a parser error.
    assert_eq!(
        kinds(
            "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id) LABEL Person PROPERTIES (id, name))"
        ),
        vec![IssueKind::KeyClause, IssueKind::LabelBeforeProperties]
    );
    assert_eq!(
        kinds(
            "CREATE PROPERTY GRAPH g VERTEX TABLES (person LABEL Person PROPERTIES (id) LABEL Human PROPERTIES (name))"
        ),
        vec![
            IssueKind::LabelBeforeProperties,
            IssueKind::MultipleLabels,
            IssueKind::LabelBeforeProperties
        ]
    );
    assert_eq!(
        kinds(
            "CREATE PROPERTY GRAPH g VERTEX TABLES (person PROPERTIES (id, upper(name) AS uname) LABEL P)"
        ),
        vec![IssueKind::PropertyExpression]
    );
    assert_eq!(
        kinds("create property graph g vertex tables (person default label)"),
        vec![IssueKind::DefaultLabel]
    );
    assert_eq!(
        kinds("ALTER PROPERTY GRAPH social ADD VERTEX TABLES (lives)"),
        vec![IssueKind::AlterUnsupported]
    );
    assert_eq!(
        kinds("CREATE PROPERTY GRAPH g VERTEX TABLES (person LABEL Person NO PROPERTIES)"),
        vec![IssueKind::LabelBeforeProperties]
    );
    // And these ran fine.
    for ok in [
        "CREATE PROPERTY GRAPH g VERTEX TABLES (person PROPERTIES (id, name AS full_name) LABEL Person) EDGE TABLES (knows SOURCE KEY (src) REFERENCES person (id) DESTINATION KEY (dst) REFERENCES person (id) PROPERTIES (since) LABEL Knows)",
        "CREATE OR REPLACE PROPERTY GRAPH g2 VERTEX TABLES (Person PROPERTIES (id, name) LABEL Human)",
        "CREATE PROPERTY GRAPH IF NOT EXISTS g5 VERTEX TABLES (person)",
        "CREATE PROPERTY GRAPH g1 VERTEX TABLES (person NO PROPERTIES LABEL Person)",
        "CREATE PROPERTY GRAPH g2 VERTEX TABLES (person PROPERTIES ARE ALL COLUMNS LABEL Person) EDGE TABLES (knows SOURCE KEY (src) REFERENCES person (id) DESTINATION KEY (dst) REFERENCES person (id) PROPERTIES ARE ALL COLUMNS EXCEPT (src) LABEL Knows)",
        "CREATE PROPERTY GRAPH g3 VERTEX TABLES (person LABEL Person IN kind (a, b))",
        "CREATE PROPERTY GRAPH \"g_quoted\" VERTEX TABLES (\"person\" LABEL \"Person\")",
        "-- ALTER PROPERTY GRAPH g\nselect 1",
    ] {
        assert!(kinds(ok).is_empty(), "{ok}: {:?}", kinds(ok));
    }
}

#[test]
fn pattern_checks_match_what_duckpgq_rejects() {
    let q = |m: &str, c: &str| format!("FROM GRAPH_TABLE (g MATCH {m} COLUMNS ({c}))");
    assert_eq!(
        kinds(&q("(a:Person)-[k:Knows|Likes]->(b:Person)", "a.id")),
        vec![IssueKind::LabelExpression]
    );
    assert_eq!(
        kinds(&q("(a:Person)->(b:Person)", "a.id")),
        vec![IssueKind::AbbreviatedEdge]
    );
    assert_eq!(
        kinds(&q(
            "ALL SHORTEST (a:Person)-[k:Knows]->{1,3}(b:Person)",
            "a.id"
        )),
        vec![IssueKind::SearchUnsupported]
    );
    assert_eq!(
        kinds(&q(
            "SHORTEST 2 (a:Person)-[k:Knows]->{1,3}(b:Person)",
            "a.id"
        )),
        vec![IssueKind::SearchUnsupported]
    );
    assert_eq!(
        kinds(&q("(a:Person)<-[k:Knows]->(b:Person)", "a.id")),
        vec![IssueKind::BothArrowsMatchNothing]
    );
    assert_eq!(
        kinds(&q(
            "p = ANY SHORTEST (a:Person WHERE a.id = 1)-[k:Knows]->{1,4}(b:Person)",
            "p"
        )),
        vec![IssueKind::PathVariableColumn]
    );
    assert_eq!(
        kinds(&q(
            "(a:Person)-[k:Knows]->(b:Person)",
            "element_id(a) AS ea"
        )),
        vec![IssueKind::PathFunctionOnElement]
    );
    assert_eq!(
        kinds(&q(
            "p = ANY SHORTEST (a:Person)-[k:Knows]->{1,4}(b:Person)",
            "k.since"
        )),
        vec![IssueKind::QuantifiedEdgeColumn]
    );
    // Forms DuckPGQ ran.
    for (m, c) in [
        (
            "(a:Person)-[k:Knows]->(b:Person)",
            "a.id AS a_id, b.id AS b_id, k.since",
        ),
        ("(a IS Person)-[k IS Knows]->(b IS Person)", "a.name"),
        ("(a:Person)-[k:Knows]-(b:Person)", "a.id"),
        (
            "(a:Person)-[k:Knows WHERE k.since > 2011]->(b:Person)",
            "a.id",
        ),
        (
            "p = ANY SHORTEST (a:Person WHERE a.id = 1)-[k:Knows]->{1,4}(b:Person)",
            "a.id AS a_id, b.id AS b_id, path_length(p) AS len, vertices(p) AS vs, edges(p) AS es, element_id(p) AS eid",
        ),
        ("ANY SHORTEST (a:Person)-[k:Knows]->*(b:Person)", "a.id"),
        ("(a:Person)-[k:Knows]->?(b:Person)", "a.id, b.id"),
        (
            "(a:Person)-[k:Knows]->(b:Person), (b)-[k2:Knows]->(c:Person)",
            "a.id",
        ),
        ("(a)-[k]->(b)", "a, k"),
    ] {
        assert!(
            kinds(&q(m, c)).is_empty(),
            "{m} / {c}: {:?}",
            kinds(&q(m, c))
        );
    }
}

#[test]
fn issue_spans_point_at_the_problem() {
    let sql = "CREATE PROPERTY GRAPH g VERTEX TABLES (person KEY (id) LABEL P)";
    let issues = check_statement(sql);
    assert_eq!(issues[0].span.slice(sql), "KEY");
    let sql = "FROM GRAPH_TABLE (g MATCH (a:Person)->(b:Person) COLUMNS (a.id))";
    let issues = check_statement(sql);
    assert_eq!(issues[0].span.slice(sql), "->");
    // Every issue has a translation key and English text.
    for k in [
        IssueKind::AlterUnsupported,
        IssueKind::QuantifiedEdgeColumn,
        IssueKind::LabelExpression,
    ] {
        assert!(k.key().starts_with("services.duckdb.graph.issue."));
        assert!(!k.english().is_empty());
    }
}

#[test]
fn two_word_graph_table_is_located() {
    let sql =
        "SELECT * FROM GRAPH \n TABLE (g MATCH (a:Person)-[k:Knows]->(b:Person) COLUMNS (a.name))";
    let calls = graph_table_calls(sql);
    assert_eq!(calls.len(), 1);
    let call = &calls[0];
    assert_eq!(call.graph_name.as_ref().unwrap().0, "g");
    assert!(call.pattern.is_ok());
    assert_eq!(
        call.pattern_span.slice(sql).trim(),
        "(a:Person)-[k:Knows]->(b:Person)"
    );
    assert_eq!(call.columns_span.unwrap().slice(sql), "a.name");
    // Not inside strings.
    assert!(graph_table_calls("select 'graph table (g match (a))'").is_empty());
}

#[test]
fn column_items_and_output_names() {
    let sql = "FROM GRAPH_TABLE (g MATCH (a) COLUMNS (a.id, a.Name AS Who, vertices(p), \"weird col\".x, path_length(p) AS len))";
    let call = &graph_table_calls(sql)[0];
    let items = column_items(sql, call.columns_span.unwrap());
    let names: Vec<String> = items.iter().map(|i| i.output_name()).collect();
    assert_eq!(names, vec!["id", "Who", "vertices(p)", "x", "len"]);
    assert_eq!(
        items[2].call(),
        Some(("vertices".to_string(), "p".to_string()))
    );
    assert_eq!(items[1].span.slice(sql), "a.Name AS Who");
}

// ---- row-id gap guard ------------------------------------------------------

#[test]
fn quantified_uses_collect_graphs_and_labels() {
    let sql = "FROM GRAPH_TABLE (social MATCH ANY SHORTEST (a:Person)-[k:Knows]->{1,3}(b:Person) COLUMNS (a.id)); \
               FROM GRAPH_TABLE (other MATCH (a:Person)-[k:Knows]->(b) COLUMNS (a.id)); \
               FROM GRAPH_TABLE (main.loose MATCH (a)-[k:Knows]->+(b) COLUMNS (a.id))";
    let uses = quantified_uses(sql);
    assert_eq!(
        uses,
        vec![
            QuantifiedUse {
                graph: "social".to_string(),
                vertex_labels: Some(vec!["Person".to_string()]),
            },
            QuantifiedUse {
                graph: "loose".to_string(),
                vertex_labels: None,
            },
        ]
    );
    let q = gap_tables_query(&uses).unwrap();
    assert!(
        q.text
            .contains("lower(property_graph) IN ('social', 'loose')")
    );
    assert!(gap_tables_query(&[]).is_none());
}

#[test]
fn gap_guard_reads_counts_like_duckdb_reports_them() {
    let uses = vec![QuantifiedUse {
        graph: "social".to_string(),
        vertex_labels: Some(vec!["Person".to_string()]),
    }];
    let c = cols(&["property_graph", "table_name", "label", "schema"]);
    let rows = vec![
        vec![s("social"), s("Person"), s("Person"), s("")],
        vec![s("social"), s("City"), s("Place"), s("")],
        vec![s("social"), s("people2"), s("Person"), s("soc")],
    ];
    let tables = parse_gap_tables(
        &CatalogResult {
            id: GAP_TABLES_ID,
            columns: &c,
            rows: &rows,
        },
        &uses,
    );
    assert_eq!(
        tables,
        vec![
            (None, "Person".to_string()),
            (Some("soc".to_string()), "people2".to_string())
        ]
    );
    let q = gap_counts_query(&tables).unwrap();
    assert_eq!(
        q.text,
        "SELECT 'Person' AS table_name, count(*) AS row_count, coalesce(max(rowid) + 1, 0) AS rowid_span FROM Person \
         UNION ALL SELECT 'soc.people2' AS table_name, count(*) AS row_count, coalesce(max(rowid) + 1, 0) AS rowid_span FROM soc.people2"
    );
    // After `DELETE FROM person WHERE id=2; INSERT …` DuckDB reported 5 rows
    // over row ids 0,2,3,4,5 (span 6): the query that crashed. Deleting the
    // last row leaves no gap (4 rows, span 4) and ran fine.
    let c = cols(&["table_name", "row_count", "rowid_span"]);
    let rows = vec![
        vec![s("Person"), n(5), n(6)],
        vec![s("soc.people2"), n(4), n(4)],
    ];
    let gaps = parse_gap_counts(&CatalogResult {
        id: GAP_COUNTS_ID,
        columns: &c,
        rows: &rows,
    });
    assert_eq!(gaps.len(), 1);
    assert_eq!(gaps[0].table, "Person");
    assert!(gaps[0].english().contains("Person"));
}

// ---- expand, stats (relational defaults on DuckDB) -------------------------

#[test]
fn expand_runs_relational_sql_with_duckdb_quoting() {
    let g = &social_graphs()[0];
    let q = DuckPgqGraph
        .expand_queries(
            g,
            &ExpandRequest {
                vertex_table: "Person".to_string(),
                key: vec![json!(1)],
                direction: ExpandDirection::Outgoing,
                edge_labels: vec!["Knows".to_string()],
                limit: 50,
            },
        )
        .unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(
        q[0].sql,
        "SELECT e.src AS e__src, e.dst AS e__dst, e.id AS e__id, e.since AS e__since, n.id AS n__id, n.age AS n__age, n.name AS n__name FROM knows e JOIN Person n ON n.id = e.dst WHERE e.src = 1 LIMIT 50"
    );
}

#[test]
fn stats_queries_cover_every_table() {
    let g = &social_graphs()[0];
    let stats = DuckPgqGraph.stats_queries(g);
    assert!(stats.iter().any(
        |s| matches!(&s.kind, StatsKind::OrphanCount { vertex_table } if vertex_table == "City")
    ));
    assert!(
        stats
            .iter()
            .any(|s| matches!(&s.kind, StatsKind::TopHubs { edge_table } if edge_table == "knows"))
    );
    assert!(summary_query(g).text == "FROM summarize_property_graph(social)");
}

#[test]
fn summary_parses_the_real_summarize_row_shape() {
    let c = cols(&[
        "table_name",
        "is_vertex_table",
        "source_table",
        "destination_table",
        "vertex_count",
        "edge_count",
        "unique_source_count",
        "unique_destination_count",
        "isolated_sources",
        "isolated_destinations",
        "avg_in_degree",
        "min_in_degree",
        "max_in_degree",
        "q25_in_degree",
        "q50_in_degree",
        "q75_in_degree",
        "avg_out_degree",
        "min_out_degree",
        "max_out_degree",
        "q25_out_degree",
        "q50_out_degree",
        "q75_out_degree",
    ]);
    let f = CellValue::F64;
    let rows = vec![
        vec![
            s("Person"),
            CellValue::Bool(true),
            NULL,
            NULL,
            n(4),
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
            NULL,
        ],
        vec![
            s("knows"),
            CellValue::Bool(false),
            s("Person"),
            s("Person"),
            NULL,
            n(3),
            n(2),
            n(2),
            n(2),
            n(2),
            f(1.5),
            n(1),
            n(2),
            n(1),
            n(2),
            n(2),
            f(1.5),
            n(1),
            n(2),
            n(1),
            n(2),
            n(2),
        ],
    ];
    let sum = parse_summary(&CatalogResult {
        id: SUMMARY_ID,
        columns: &c,
        rows: &rows,
    });
    assert_eq!(sum.len(), 2);
    assert_eq!(sum[0].vertex_count, Some(4));
    assert!(sum[0].is_vertex_table);
    assert_eq!(sum[1].edge_count, Some(3));
    assert_eq!(sum[1].isolated_sources, Some(2));
    assert_eq!(sum[1].out_degree.avg, Some(1.5));
    assert_eq!(sum[1].in_degree.max, Some(2.0));
}

#[test]
fn pagerank_parses_key_and_score() {
    let c = cols(&["id", "pagerank"]);
    let rows = vec![
        vec![n(3), CellValue::F64(0.327)],
        vec![n(2), CellValue::F64(0.176)],
    ];
    let r = parse_pagerank(&CatalogResult {
        id: "x",
        columns: &c,
        rows: &rows,
    });
    assert_eq!(r, vec![("3".to_string(), 0.327), ("2".to_string(), 0.176)]);
}

// ---- paths -------------------------------------------------------------------

#[test]
fn shortest_path_query_and_decode() {
    let g = &social_graphs()[0];
    let q = shortest_path_query(
        &DuckPgqGraph,
        g,
        &ShortestPathRequest {
            vertex_table: "Person".to_string(),
            from_key: vec![json!(1)],
            to_key: Some(vec![json!(5)]),
            edge_table: None,
            direction: ExpandDirection::Outgoing,
            max_hops: Some(4),
            limit: 10,
        },
    )
    .unwrap();
    assert!(q.sql.contains(
        "MATCH p = ANY SHORTEST (a:Person WHERE a.id = 1)-[e:Knows]->{1,4}(b:Person WHERE b.id = 5)"
    ));
    assert!(q.sql.contains(
        "COLUMNS (path_length(p) AS hops, vertices(p) AS vertex_rowids, edges(p) AS edge_rowids)"
    ));
    assert!(q.sql.contains("{'id': v.id, 'age': v.age, 'name': v.name}"));
    assert!(q.sql.contains("JOIN knows x ON x.rowid = u.rid"));
    // What that query returned on DuckDB (1 → 2 → 3 → 5), as the driver
    // renders lists of structs.
    let c = cols(&["hops", PATH_VERTICES_COLUMN, PATH_EDGES_COLUMN]);
    let rows = vec![vec![
        n(3),
        s(
            r#"[{"id":1,"age":30,"name":"Ann"},{"id":2,"age":40,"name":"Bob"},{"id":3,"age":50,"name":"Cy"},{"id":5,"age":33,"name":"Ed"}]"#,
        ),
        s(
            r#"[{"src":1,"dst":2,"id":100,"since":2010},{"src":2,"dst":3,"id":101,"since":2012},{"src":3,"dst":5,"id":102,"since":2015}]"#,
        ),
    ]];
    let r = q.spec.decode(&c, &rows);
    assert_eq!(r.nodes.len(), 4);
    assert_eq!(r.edges.len(), 3);
    assert_eq!(r.paths.len(), 1);
    assert_eq!(
        r.paths[0].nodes,
        vec!["Person:1", "Person:2", "Person:3", "Person:5"]
    );
    // Keyless DuckPGQ edges get the same id an expand would give them.
    assert_eq!(r.paths[0].edges[0], "Knows:Person:1->Person:2");
    assert_eq!(r.node("Person:2").unwrap().properties["name"], json!("Bob"));
    assert_eq!(
        r.edge("Knows:Person:2->Person:3").unwrap().properties["since"],
        json!(2012)
    );
}

#[test]
fn backwards_hops_keep_edge_direction() {
    let g = &social_graphs()[0];
    let q = shortest_path_query(
        &DuckPgqGraph,
        g,
        &ShortestPathRequest {
            vertex_table: "Person".to_string(),
            from_key: vec![json!(3)],
            to_key: None,
            edge_table: Some("knows".to_string()),
            direction: ExpandDirection::Incoming,
            max_hops: None,
            limit: 5,
        },
    )
    .unwrap();
    assert!(q.sql.contains("MATCH p = ANY SHORTEST (b:Person WHERE NOT (b.id = 3))-[e:Knows]->+(a:Person WHERE a.id = 3)"), "{}", q.sql);
    assert!(q.sql.contains("ORDER BY u.i DESC"));
    let c = cols(&["hops", PATH_VERTICES_COLUMN, PATH_EDGES_COLUMN]);
    let rows = vec![vec![
        n(1),
        s(r#"[{"id":3},{"id":2}]"#),
        s(r#"[{"src":2,"dst":3}]"#),
    ]];
    let r = q.spec.decode(&c, &rows);
    let e = &r.edges[0];
    assert_eq!(
        (e.source.as_str(), e.target.as_str()),
        ("Person:2", "Person:3")
    );
    assert_eq!(r.paths[0].nodes, vec!["Person:3", "Person:2"]);
}

#[test]
fn shortest_path_rejects_bad_requests() {
    let g = &social_graphs()[0];
    let mut req = ShortestPathRequest {
        vertex_table: "Nope".to_string(),
        from_key: vec![json!(1)],
        to_key: None,
        edge_table: None,
        direction: ExpandDirection::Outgoing,
        max_hops: Some(3),
        limit: 5,
    };
    assert!(shortest_path_query(&DuckPgqGraph, g, &req).is_err());
    req.vertex_table = "City".to_string();
    // No City → City edge table.
    assert!(shortest_path_query(&DuckPgqGraph, g, &req).is_err());
    req.vertex_table = "Person".to_string();
    req.from_key = vec![];
    assert!(shortest_path_query(&DuckPgqGraph, g, &req).is_err());
}

const USER_PATH_SQL: &str = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id=1)-[k:Knows]->{1,4}(b:Person) COLUMNS (a.id AS a_id, b.id AS b_id, path_length(p) AS len, vertices(p) AS vs, edges(p) AS es, element_id(p) AS eid))";

/// The real result of [`USER_PATH_SQL`] (row ids 0..4 are ids 1,2,3,4,5).
fn user_path_result() -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    (
        cols(&["a_id", "b_id", "len", "vs", "es", "eid"]),
        vec![
            vec![
                n(1),
                n(5),
                n(3),
                s("[0,1,2,4]"),
                s("[0,1,2]"),
                s("[0,0,1,1,2,2,4]"),
            ],
            vec![n(1), n(3), n(2), s("[0,1,2]"), s("[0,1]"), s("[0,0,1,1,2]")],
            vec![n(1), n(2), n(1), s("[0,1]"), s("[0]"), s("[0,0,1]")],
        ],
    )
}

type Table = (Vec<ResultColumn>, Vec<Vec<CellValue>>);

/// (vertex lookup, edge lookup) answers for [`USER_PATH_SQL`].
fn lookup_rows() -> (Table, Table) {
    let vc = cols(&["__sqlly_rowid", "id", "age", "name"]);
    let vr = vec![
        vec![n(0), n(1), n(30), s("Ann")],
        vec![n(1), n(2), n(40), s("Bob")],
        vec![n(2), n(3), n(50), s("Cy")],
        vec![n(4), n(5), n(33), s("Ed")],
    ];
    let ec = cols(&["__sqlly_rowid", "src", "dst", "id", "since"]);
    let er = vec![
        vec![n(0), n(1), n(2), n(100), n(2010)],
        vec![n(1), n(2), n(3), n(101), n(2012)],
        vec![n(2), n(3), n(5), n(102), n(2015)],
    ];
    ((vc, vr), (ec, er))
}

#[test]
fn user_rowid_paths_are_detected_looked_up_and_decoded() {
    let g = &social_graphs()[0];
    let (c, rows) = user_path_result();
    let found = detect_rowid_paths(USER_PATH_SQL, &c, g);
    assert_eq!(found.len(), 1);
    let p = &found[0];
    assert_eq!(p.vertices_column.as_deref(), Some("vs"));
    assert_eq!(p.edges_column.as_deref(), Some("es"));
    assert_eq!(p.element_id_column.as_deref(), Some("eid"));
    let prefix = path_prefix(0);
    let qs = p.lookup_queries(&prefix, &c, &rows);
    assert_eq!(qs.len(), 2);
    assert_eq!(
        qs[0].text,
        "SELECT rowid AS __sqlly_rowid, id, age, name FROM Person WHERE rowid IN (0, 1, 2, 4)"
    );
    assert_eq!(
        qs[1].text,
        "SELECT rowid AS __sqlly_rowid, src, dst, id, since FROM knows WHERE rowid IN (0, 1, 2)"
    );
    let ((vc, vr), (ec, er)) = lookup_rows();
    let v_id = format!("{prefix}.v.0");
    let e_id = format!("{prefix}.e.0");
    let lookups = [
        CatalogResult {
            id: &v_id,
            columns: &vc,
            rows: &vr,
        },
        CatalogResult {
            id: &e_id,
            columns: &ec,
            rows: &er,
        },
    ];
    let r = p.decode(&prefix, &c, &rows, &lookups);
    assert_eq!(r.paths.len(), 3);
    assert_eq!(
        r.paths[0].nodes,
        vec!["Person:1", "Person:2", "Person:3", "Person:5"]
    );
    assert_eq!(r.paths[2].row, 2);
    assert_eq!(r.nodes.len(), 4);
    assert_eq!(r.edges.len(), 3);

    // The whole-result entry point merges these paths with the projected
    // a_id / b_id columns: same node ids, so no duplicates.
    let all = user_result_graph(USER_PATH_SQL, &c, &rows, g, &lookups);
    assert_eq!(all.paths.iter().filter(|p| p.nodes.len() > 2).count(), 2);
    assert!(all.node("Person:5").is_some());
    assert_eq!(
        all.nodes.len(),
        4,
        "{:?}",
        all.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()
    );
    // No shortcut edge from a to b for the quantified hop.
    assert_eq!(
        all.edges.len(),
        3,
        "{:?}",
        all.edges.iter().map(|e| &e.id).collect::<Vec<_>>()
    );
    assert!(all.edge("Knows:Person:1->Person:5").is_none());
    assert_eq!(all.paths.len(), 3);
}

#[test]
fn element_id_alone_is_enough() {
    let g = &social_graphs()[0];
    let sql = "FROM GRAPH_TABLE (social MATCH p = ANY SHORTEST (a:Person WHERE a.id=1)-[k:Knows]->{1,4}(b:Person) COLUMNS (element_id(p)))";
    let c = cols(&["element_id(p)"]);
    let rows = [vec![s("[0,0,1,1,2]")]];
    let found = detect_rowid_paths(sql, &c, g);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].row_ids(&c, &rows[0]), (vec![0, 1, 2], vec![0, 1]));
}

#[test]
fn unresolved_rowids_skip_the_path() {
    let g = &social_graphs()[0];
    let (c, rows) = user_path_result();
    let p = &detect_rowid_paths(USER_PATH_SQL, &c, g)[0];
    // No lookups answered: no paths, no panic.
    assert!(p.decode(&path_prefix(0), &c, &rows, &[]).paths.is_empty());
}

#[test]
fn struct_columns_flatten_into_element_properties() {
    let g = &social_graphs()[0];
    // `COLUMNS (a, k)` as DuckDB returned it.
    let sql = "FROM GRAPH_TABLE (social MATCH (a:Person)-[k:Knows]->(b:Person) COLUMNS (a, k, b.id AS b_id))";
    let c = cols(&["a", "k", "b_id"]);
    let rows = vec![
        vec![
            s(r#"{"id":1,"name":"Ann","age":30}"#),
            s(r#"{"id":100,"src":1,"dst":2,"since":2010}"#),
            n(2),
        ],
        vec![
            s(r#"{"id":2,"name":"Bob","age":40}"#),
            s(r#"{"id":101,"src":2,"dst":3,"since":2012}"#),
            n(3),
        ],
    ];
    let pattern = &graph_table_calls(sql)[0].pattern.pattern;
    let (fc, fr) = flatten_element_structs(&c, &rows, pattern);
    let names: Vec<&str> = fc.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        names,
        vec![
            "a.id", "a.name", "a.age", "k.id", "k.src", "k.dst", "k.since", "b_id"
        ]
    );
    assert_eq!(fr[1][1], s("Bob"));
    let r = user_result_graph(sql, &c, &rows, g, &[]);
    assert!(r.node("Person:1").is_some());
    assert_eq!(r.node("Person:1").unwrap().properties["name"], json!("Ann"));
    assert!(r.node("Person:3").is_some());
    assert_eq!(r.edges.len(), 2);
}
