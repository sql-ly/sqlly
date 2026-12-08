//! Tests for PostgreSQL SQL/PGQ. The catalog rows and plans in `fixtures/`
//! were captured from a live `postgres:19beta3` server (and the probe row
//! `pg.probe.19ga` from `postgres:19`, which has no SQL/PGQ).

use super::explain::*;
use super::*;
use crate::graph::registry::graph_engine;
use crate::graph::result::extract_graph;
use crate::graph::sqlgen::{ExpandDirection, IndexReason};
use crate::plans::parse_pg_explain_json;
use serde_json::{Value, json};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::GraphFeature;
use sqlly_lang::graph::model::sample_social_graph;
use sqlly_lang::graph::pattern::parse_pgq_pattern;

struct Fixture {
    sets: Vec<(String, Vec<ResultColumn>, Vec<Vec<CellValue>>)>,
}

impl Fixture {
    fn load() -> Self {
        let doc: Value =
            serde_json::from_str(include_str!("fixtures/catalog_pg19beta3.json")).unwrap();
        let mut sets = Vec::new();
        for (id, set) in doc.as_object().unwrap() {
            let columns = set["columns"]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| ResultColumn {
                    name: c.as_str().unwrap().to_string(),
                    data_type: "text".into(),
                    nullable: true,
                })
                .collect();
            let rows = set["rows"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| {
                    r.as_array()
                        .unwrap()
                        .iter()
                        .map(|c| match c.as_str() {
                            Some(s) => CellValue::String(s.to_string()),
                            None => CellValue::Null,
                        })
                        .collect()
                })
                .collect();
            sets.push((id.clone(), columns, rows));
        }
        Fixture { sets }
    }

    /// Results as the caller hands them back; `rename` maps fixture ids to
    /// query ids.
    fn results(&self, ids: &[(&str, &'static str)]) -> Vec<CatalogResult<'_>> {
        ids.iter()
            .map(|(fixture_id, as_id)| {
                let (_, columns, rows) = self
                    .sets
                    .iter()
                    .find(|(id, _, _)| id == fixture_id)
                    .unwrap();
                CatalogResult {
                    id: as_id,
                    columns,
                    rows,
                }
            })
            .collect()
    }
}

fn loaded_graphs() -> Vec<PropertyGraph> {
    let f = Fixture::load();
    PgPgqGraph
        .parse_graphs(&f.results(&[(ELEMENTS_ID, ELEMENTS_ID), (LABELS_ID, LABELS_ID)]))
        .unwrap()
}

fn social() -> PropertyGraph {
    loaded_graphs()
        .into_iter()
        .find(|g| g.name == "social")
        .unwrap()
}

fn engine() -> &'static dyn crate::graph::registry::GraphEngine {
    graph_engine(GraphTarget::Native(GraphDialect::PgPgq))
}

// ---- probe and version gating ------------------------------------------

#[test]
fn probe_query_checks_the_catalog_and_keeps_its_id() {
    let q = postgres_probe_query();
    assert_eq!(q.id, PROBE_ID);
    assert!(
        q.text
            .contains("to_regclass('pg_catalog.pg_propgraph_element')")
    );
    assert!(q.text.contains("AS has_sql_pgq"));
    assert_eq!(PgPgqGraph.probe_queries(), vec![q]);
}

#[test]
fn beta3_with_catalogs_speaks_sql_pgq() {
    let f = Fixture::load();
    let probe = parse_postgres_probe(&f.results(&[("pg.probe", PROBE_ID)])).unwrap();
    assert_eq!(probe.server_version_num, Some(190000));
    assert_eq!(probe.extensions, vec!["plpgsql"]);
    assert_eq!(probe.has_sql_pgq, Some(true));
    let profile = resolve_postgres_graph_profile(DatabaseType::Postgres, &probe);
    assert_eq!(profile.primary(), Some(GraphDialect::PgPgq));
    for feature in [
        GraphFeature::Grammar,
        GraphFeature::PatternIntelliSense,
        GraphFeature::SchemaTree,
        GraphFeature::GenerateFromForeignKeys,
        GraphFeature::ResultGraphView,
        GraphFeature::ExpandOnDoubleClick,
        GraphFeature::CrossEngine,
        GraphFeature::PlanAnnotations,
        GraphFeature::IndexAdvisor,
        GraphFeature::StatsPanel,
    ] {
        assert!(profile.supports(feature), "{feature:?}");
    }
    assert_eq!(
        GraphTarget::for_profile(DatabaseType::Postgres, &profile),
        Some(GraphTarget::Native(GraphDialect::PgPgq))
    );
}

#[test]
fn release_19_without_catalogs_falls_back_to_ctes() {
    let f = Fixture::load();
    let probe = parse_postgres_probe(&f.results(&[("pg.probe.19ga", PROBE_ID)])).unwrap();
    assert_eq!(probe.server_version_num, Some(190000));
    assert_eq!(probe.has_sql_pgq, Some(false));
    let profile = resolve_postgres_graph_profile(DatabaseType::Postgres, &probe);
    assert!(profile.dialects.is_empty());
    assert!(profile.cte_fallback);
    assert_eq!(
        GraphTarget::for_profile(DatabaseType::Postgres, &profile),
        Some(GraphTarget::Relational(Dialect::Postgres))
    );
    assert!(!profile.supports(GraphFeature::SchemaTree));
    assert!(profile.supports(GraphFeature::CteRewrite));
}

#[test]
fn version_rule_applies_without_the_flag_and_the_flag_wins_with_it() {
    let probe = |v: &str, flag: Option<bool>, ext: &[&str]| PgServerProbe {
        server_version: Some(v.to_string()),
        server_version_num: None,
        extensions: ext.iter().map(|s| s.to_string()).collect(),
        has_sql_pgq: flag,
    };
    let dialects =
        |p: &PgServerProbe| resolve_postgres_graph_profile(DatabaseType::Postgres, p).dialects;
    assert!(dialects(&probe("18.2", None, &[])).is_empty());
    assert_eq!(
        dialects(&probe("19.1", None, &[])),
        vec![GraphDialect::PgPgq]
    );
    assert!(dialects(&probe("19.0", Some(false), &[])).is_empty());
    // A development build with the catalogs, whatever it calls itself.
    assert_eq!(
        dialects(&probe("18devel", Some(true), &[])),
        vec![GraphDialect::PgPgq]
    );
    assert_eq!(
        dialects(&probe("19beta3", Some(true), &["plpgsql", "age"])),
        vec![GraphDialect::PgPgq, GraphDialect::PgAge]
    );
    assert_eq!(
        dialects(&probe("16.4", Some(false), &["age"])),
        vec![GraphDialect::PgAge]
    );
    // Managed PostgreSQL services take the same path.
    assert_eq!(
        resolve_postgres_graph_profile(DatabaseType::Neon, &probe("19.0", Some(true), &[]))
            .dialects,
        vec![GraphDialect::PgPgq]
    );
    // Other families ignore the flag.
    assert!(
        resolve_postgres_graph_profile(DatabaseType::MySql, &probe("19.0", Some(true), &[]))
            .dialects
            .is_empty()
    );
}

#[test]
fn probe_errors_are_reported() {
    assert!(matches!(
        parse_postgres_probe(&[]),
        Err(GraphCatalogError::MissingResult(_))
    ));
    let cols = vec![ResultColumn {
        name: "server_version".into(),
        data_type: "text".into(),
        nullable: true,
    }];
    let rows: Vec<Vec<CellValue>> = vec![];
    let r = [CatalogResult {
        id: PROBE_ID,
        columns: &cols,
        rows: &rows,
    }];
    assert!(matches!(
        parse_postgres_probe(&r),
        Err(GraphCatalogError::Malformed(_))
    ));
    // An old probe without the flag column.
    let rows = vec![vec![CellValue::String("19.1".into())]];
    let r = [CatalogResult {
        id: PROBE_ID,
        columns: &cols,
        rows: &rows,
    }];
    assert_eq!(parse_postgres_probe(&r).unwrap().has_sql_pgq, None);
}

// ---- catalog (feature 6) -------------------------------------------------

#[test]
fn catalog_queries_name_the_real_catalogs() {
    let qs = PgPgqGraph.list_graphs_queries();
    assert_eq!(
        qs.iter().map(|q| q.id.as_str()).collect::<Vec<_>>(),
        vec![ELEMENTS_ID, LABELS_ID]
    );
    let all = format!("{}{}", qs[0].text, qs[1].text);
    for name in [
        "pg_propgraph_element",
        "pg_propgraph_label",
        "pg_propgraph_element_label",
        "pg_propgraph_label_property",
        "pg_propgraph_property",
        "pgesrckey",
        "pgedestref",
        "plpexpr",
        "pgptypid",
    ] {
        assert!(all.contains(name), "{name}");
    }
}

#[test]
fn loaded_social_graph_matches_the_shared_fixture() {
    let graphs = loaded_graphs();
    assert_eq!(
        graphs.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        vec!["g2b", "social"]
    );
    let mut loaded = social();
    assert_eq!(loaded.schema.as_deref(), Some("public"));
    assert_eq!(loaded.dialect, Some(GraphDialect::PgPgq));
    assert!(loaded.validate().is_empty());
    // Same structure as the shared fixture once schema and types are
    // dropped (the fixture is what the DDL in the live tests created).
    loaded.schema = None;
    loaded.dialect = None;
    for v in &mut loaded.vertex_tables {
        v.table.schema = None;
        v.labels
            .iter_mut()
            .flat_map(|l| &mut l.properties)
            .for_each(|p| p.data_type = None);
    }
    for e in &mut loaded.edge_tables {
        e.table.schema = None;
        e.labels
            .iter_mut()
            .flat_map(|l| &mut l.properties)
            .for_each(|p| p.data_type = None);
    }
    assert_eq!(loaded, sample_social_graph());
}

#[test]
fn property_types_expressions_and_default_labels_are_kept() {
    let s = social();
    let post = s.vertex("post").unwrap();
    assert_eq!(
        post.labels[0].properties[2].data_type.as_deref(),
        Some("timestamp with time zone")
    );
    let tagged = s.edge("tagged").unwrap();
    assert_eq!(tagged.labels[0].name, "Tagged");
    assert!(tagged.labels[0].properties.is_empty());

    let g2 = loaded_graphs()
        .into_iter()
        .find(|g| g.name == "g2b")
        .unwrap();
    let staff = g2.vertex("Staff Member").unwrap();
    assert_eq!(staff.table, TableRef::new(Some("public"), "emp"));
    let names: Vec<&str> = staff.labels.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(names, vec!["worker", "Person", "Staff Member"]);
    let pay = &staff.labels[0].properties[0];
    assert_eq!(pay.name, "pay");
    assert_eq!(pay.expression.as_deref(), Some("(salary * 12)"));
    assert_eq!(staff.labels[0].properties[1].expression, None);
    // The DDL generator writes the expression back.
    let ddl = engine().create_graph_ddl(&g2).unwrap();
    assert!(ddl.starts_with("CREATE PROPERTY GRAPH public.g2b"), "{ddl}");
    assert!(
        ddl.contains("public.emp AS \"Staff Member\" KEY (id)"),
        "{ddl}"
    );
    assert!(
        ddl.contains("LABEL worker PROPERTIES ((salary * 12) AS pay, dept)"),
        "{ddl}"
    );
}

#[test]
fn malformed_catalog_results_are_errors() {
    let f = Fixture::load();
    assert!(matches!(
        PgPgqGraph.parse_graphs(&f.results(&[(ELEMENTS_ID, ELEMENTS_ID)])),
        Err(GraphCatalogError::MissingResult(_))
    ));
    // Labels in place of elements: no `kind` column.
    assert!(matches!(
        PgPgqGraph.parse_graphs(&f.results(&[(LABELS_ID, ELEMENTS_ID), (LABELS_ID, LABELS_ID)])),
        Err(GraphCatalogError::Malformed(_))
    ));
    assert!(json_names(Some("not json".into())).is_err());
    assert_eq!(
        json_names(Some("[\"a\", null, \"b\"]".into())).unwrap(),
        vec!["a"]
    );
}

#[test]
fn empty_catalog_has_no_graphs() {
    let cols = |names: &[&str]| -> Vec<ResultColumn> {
        names
            .iter()
            .map(|n| ResultColumn {
                name: n.to_string(),
                data_type: "text".into(),
                nullable: true,
            })
            .collect()
    };
    let ec = cols(&["graph_schema", "graph_name", "alias", "kind", "table_name"]);
    let lc = cols(&["graph_schema", "graph_name", "alias", "label"]);
    let rows: Vec<Vec<CellValue>> = vec![];
    let r = [
        CatalogResult {
            id: ELEMENTS_ID,
            columns: &ec,
            rows: &rows,
        },
        CatalogResult {
            id: LABELS_ID,
            columns: &lc,
            rows: &rows,
        },
    ];
    assert!(PgPgqGraph.parse_graphs(&r).unwrap().is_empty());
}

// ---- pattern IntelliSense against a loaded graph (feature 2) -------------

#[test]
fn loaded_graph_drives_edge_label_completion() {
    let s = social();
    assert_eq!(s.vertex_labels(), vec!["Person", "Company", "Post", "Tag"]);
    assert_eq!(
        s.edge_labels_between(Some("Person"), Some("Post")),
        vec!["Likes"]
    );
    assert_eq!(
        s.edge_labels_between(Some("Person"), None),
        vec!["Knows", "WorksAt", "Likes"]
    );
    assert!(
        s.edge_labels_between(Some("Tag"), Some("Person"))
            .is_empty()
    );
}

// ---- grammar subset (feature 1) ------------------------------------------

fn limits(pattern: &str) -> Vec<&'static str> {
    let parsed = parse_pgq_pattern(pattern);
    pgq_unsupported(&parsed.pattern, pattern)
        .into_iter()
        .map(|l| l.kind.key())
        .collect()
}

#[test]
fn patterns_postgres_accepts_have_no_limits() {
    // Every one of these ran on 19beta3.
    for ok in [
        "(a IS \"Person\")<-[e]-(b)",
        "(a IS \"Person\"|\"Company\")",
        "(a)->(b)",
        "(a)-(b)",
        "(a)<-(b)",
        "()-[e]->(b)",
        "(a)-[e]-(b)",
        "(a)-[e WHERE e.since > date '2020-02-01']->(b)",
        "(a)-[IS \"Knows\"]->(b WHERE b.age > 30)",
        "(a)-[e]->(b)-[f]->(c)<-[g]-(d)",
        "(a)-[e]->(b) WHERE e.since IS NOT NULL",
    ] {
        assert_eq!(limits(ok), Vec::<&str>::new(), "{ok}");
    }
}

#[test]
fn patterns_postgres_rejects_are_flagged() {
    // Every one of these failed on 19beta3.
    let cases: &[(&str, &[&str])] = &[
        ("(a)-[e IS \"Knows\"]->{1,2}(b)", &["quantifier"]),
        ("p = (a)-[e]->(b)", &["path_variable"]),
        ("ANY SHORTEST (a)-[e]->(b)", &["search_prefix"]),
        ("WALK (a)-[e]->(b)", &["path_mode"]),
        ("(a)-[e]->(b), (b)-[f]->(c)", &["multiple_paths"]),
        ("((a)-[e]->(b))", &["nested_path"]),
        ("((a)-[e]->(b)){1,2}", &["nested_path", "quantifier"]),
        ("(a IS !\"Person\")", &["label_negation"]),
        ("(a IS \"Person\" & \"Person\")", &["label_conjunction"]),
        ("(a IS %)", &["label_wildcard"]),
        ("(a)~[e]~(b)", &["undirected_edge"]),
        ("(a)<-[e]->(b)", &["bidirectional_edge"]),
    ];
    for (pattern, want) in cases {
        let mut got = limits(pattern);
        got.sort_unstable();
        let mut want = want.to_vec();
        want.sort_unstable();
        assert_eq!(got, want, "{pattern}");
    }
}

#[test]
fn limit_spans_point_at_the_construct() {
    let text = "(a)-[e IS \"Knows\"]->{1,2}(b)";
    let parsed = parse_pgq_pattern(text);
    let l = pgq_unsupported(&parsed.pattern, text);
    assert_eq!(l.len(), 1);
    assert_eq!(l[0].span.slice(text), "{1,2}");
    let text = "p = (a)-[e]->(b)";
    let l = pgq_unsupported(&parse_pgq_pattern(text).pattern, text);
    assert_eq!(l[0].span.slice(text), "p");
}

// ---- expand (feature 11) -------------------------------------------------

fn person_expand() -> ExpandRequest {
    ExpandRequest {
        vertex_table: "person".into(),
        key: vec![json!(1)],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec![],
        limit: 25,
    }
}

#[test]
fn expand_over_plain_properties_matches_the_relational_default() {
    let s = social();
    let ours = engine().expand_queries(&s, &person_expand()).unwrap();
    let default = relational_expand_queries(engine(), &s, &person_expand()).unwrap();
    assert_eq!(ours, default);
    assert_eq!(ours.len(), 3);
    assert_eq!(
        ours[0].sql,
        "SELECT e.id AS e__id, e.person_id AS e__person_id, e.other_person_id AS e__other_person_id, e.since AS e__since, n.id AS n__id, n.name AS n__name, n.age AS n__age FROM public.knows e JOIN public.person n ON n.id = e.other_person_id WHERE e.person_id = 1 LIMIT 25"
    );
}

#[test]
fn expand_computes_expression_properties_in_a_derived_table() {
    let mut s = social();
    // `PROPERTIES (age, upper(name) AS shout)` on person; a computed edge
    // property; and one that collides with a join column (left out).
    s.vertex_tables[0].labels[0].properties.push(PropertyDef {
        name: "shout".into(),
        expression: Some("upper(name)".into()),
        data_type: Some("text".into()),
    });
    s.edge_tables[0].labels[0].properties.push(PropertyDef {
        name: "person_id".into(),
        expression: Some("person_id * 2".into()),
        data_type: None,
    });
    let req = ExpandRequest {
        vertex_table: "person".into(),
        key: vec![json!(7)],
        direction: ExpandDirection::Incoming,
        edge_labels: vec!["Knows".into()],
        limit: 5,
    };
    let q = engine().expand_queries(&s, &req).unwrap();
    assert_eq!(q.len(), 1);
    assert_eq!(
        q[0].sql,
        "SELECT e.id AS e__id, e.other_person_id AS e__other_person_id, e.person_id AS e__person_id, e.since AS e__since, n.id AS n__id, n.name AS n__name, n.age AS n__age, n.shout AS n__shout FROM public.knows e JOIN (SELECT id, name, age, (upper(name)) AS shout FROM public.person) n ON n.id = e.person_id WHERE e.other_person_id = 7 LIMIT 5"
    );
}

#[test]
fn sample_query_pins_each_element_by_a_unique_label() {
    let s = social();
    let q = pgq_sample_query(&s, "works_at", 10).unwrap();
    assert_eq!(
        q.sql,
        "SELECT * FROM GRAPH_TABLE (public.social MATCH (s IS \"Person\")-[e IS \"WorksAt\"]->(d IS \"Company\") COLUMNS (s.id AS s__id, s.name AS s__name, s.age AS s__age, e.role AS e__role, d.id AS d__id, d.name AS d__name)) LIMIT 10"
    );
    // The rows a live server returns for it become a graph.
    let cols: Vec<ResultColumn> = ["s__id", "s__name", "s__age", "e__role", "d__id", "d__name"]
        .iter()
        .map(|n| ResultColumn {
            name: n.to_string(),
            data_type: "text".into(),
            nullable: true,
        })
        .collect();
    let row = |p: i64, c: i64| {
        vec![
            CellValue::I64(p),
            CellValue::String(format!("p{p}")),
            CellValue::I64(30),
            CellValue::String("dev".into()),
            CellValue::I64(c),
            CellValue::String(format!("c{c}")),
        ]
    };
    let g = extract_graph(&cols, &[row(1, 2), row(3, 2)], &q.bindings);
    assert_eq!(g.nodes.len(), 3);
    assert_eq!(g.edges.len(), 2);
    assert!(g.node("person:1").is_some());
    assert!(g.node("company:2").is_some());
    assert_eq!(g.degree("company:2"), (2, 0));
    // An expand from a sampled node lands on the same node id.
    let expand = engine().expand_queries(&s, &person_expand()).unwrap();
    assert_eq!(
        crate::graph::result::node_id("person", &[json!(1)]),
        "person:1"
    );
    assert!(!expand.is_empty());
}

#[test]
fn sample_query_needs_unique_labels_and_exposed_keys() {
    let mut s = social();
    assert!(pgq_sample_query(&s, "nope", 10).is_none());
    // Key not exposed as a property.
    s.vertex_tables[1].labels[0].properties.remove(0);
    assert!(pgq_sample_query(&s, "works_at", 10).is_none());
    // Shared vertex label.
    let mut s = social();
    s.vertex_tables[1].labels[0].name = "Person".into();
    assert!(pgq_sample_query(&s, "works_at", 10).is_none());
}

// ---- stats and index advice (features 19, 20) ----------------------------

#[test]
fn existing_indexes_round_trip_into_index_advice() {
    let s = social();
    let q = existing_indexes_query(&s).unwrap();
    assert_eq!(q.id, INDEXES_ID);
    assert!(
        q.text.contains("(0, to_regclass('public.person'))"),
        "{}",
        q.text
    );
    assert!(q.text.contains("(7, to_regclass('public.tagged'))"));
    let f = Fixture::load();
    let existing = parse_existing_indexes(&s, &f.results(&[(INDEXES_ID, INDEXES_ID)])).unwrap();
    assert_eq!(existing.len(), 8);
    assert_eq!(existing[4].table, TableRef::new(Some("public"), "knows"));
    assert_eq!(existing[4].columns, vec!["id"]);
    let advice = engine().index_advice(&s, &existing);
    let ddl: Vec<&str> = advice.iter().map(|a| a.ddl.as_str()).collect();
    assert_eq!(
        ddl,
        vec![
            "CREATE INDEX ix_knows_person_id ON public.knows (person_id)",
            "CREATE INDEX ix_knows_other_person_id ON public.knows (other_person_id)",
            "CREATE INDEX ix_works_at_person_id ON public.works_at (person_id)",
            "CREATE INDEX ix_works_at_company_id ON public.works_at (company_id)",
            "CREATE INDEX ix_likes_person_id ON public.likes (person_id)",
            "CREATE INDEX ix_likes_post_id ON public.likes (post_id)",
            "CREATE INDEX ix_tagged_post_id ON public.tagged (post_id)",
            "CREATE INDEX ix_tagged_tag_id ON public.tagged (tag_id)",
        ]
    );
    assert_eq!(advice[1].reason, IndexReason::EdgeDestination);
    // Once an index leads with the column, the advice goes away.
    let mut more = existing.clone();
    more.push(ExistingIndex {
        table: TableRef::new(Some("public"), "knows"),
        columns: vec!["person_id".into(), "other_person_id".into()],
    });
    assert_eq!(engine().index_advice(&s, &more).len(), 7);
    assert!(existing_indexes_query(&PropertyGraph::new("empty")).is_none());
}

#[test]
fn stats_queries_cover_every_table() {
    let s = social();
    let stats = engine().stats_queries(&s);
    // 4 vertex counts + 4 × (edge count, degree distribution, hubs) + 4 orphans.
    assert_eq!(stats.len(), 4 + 12 + 4);
    assert!(
        stats
            .iter()
            .any(|q| q.sql == "SELECT COUNT(*) AS vertices FROM public.person")
    );
}

// ---- plan annotations (feature 18) ---------------------------------------

fn mapping(plan_json: &str, pattern: &str) -> PgqPlanMapping {
    let plan = parse_pg_explain_json(plan_json).unwrap();
    map_plan(&plan, &parse_pgq_pattern(pattern).pattern, &social())
}

#[test]
fn two_hop_plan_maps_scans_and_joins_to_hops() {
    let m = mapping(
        include_str!("fixtures/two_hop_analyze.json"),
        "(a IS \"Person\" WHERE a.id = 1)-[k IS \"Knows\"]->(b IS \"Person\")-[w IS \"WorksAt\"]->(c IS \"Company\")",
    );
    assert_eq!(m.branches.len(), 1);
    let b = &m.branches[0];
    let scans: Vec<(usize, i32, &str)> = b
        .scans
        .iter()
        .map(|s| (s.element, s.node_id, s.plan_alias.as_str()))
        .collect();
    // a = person, k = knows, b = person_1, w = works_at, c = company.
    assert_eq!(
        scans,
        vec![
            (0, 4, "person"),
            (1, 8, "knows"),
            (2, 9, "person_1"),
            (3, 6, "works_at"),
            (4, 10, "company")
        ]
    );
    assert_eq!(b.hops.len(), 2);
    assert_eq!(b.hops[0].joins, vec![3, 2]);
    assert_eq!(b.hops[1].joins, vec![2, 1]);
    assert_eq!(b.hops[0].estimated_rows, Some(3.0));
    assert_eq!(b.hops[0].actual_rows, Some(4.0));
    assert!((b.hops[0].misestimate.unwrap() - 4.0 / 3.0).abs() < 1e-9);
    // The planner joined works_at to knows directly (through b's key); that
    // hash join serves both hops.
    let hash = m.joins.iter().find(|j| j.node_id == 5).unwrap();
    assert_eq!(hash.hops, vec![0, 1]);
    assert_eq!(
        m.element_for_node(9).and_then(|e| e.variable.as_deref()),
        Some("b")
    );
    assert_eq!(m.hops_for_node(2), vec![0, 1]);
    assert_eq!(m.hops_for_node(8), vec![0]);
    assert!(m.unmatched_scans.is_empty());
    assert_eq!(m.worst_hop().map(|h| h.hop), Some(0));
}

#[test]
fn unlabelled_pattern_maps_every_union_branch() {
    let m = mapping(
        include_str!("fixtures/any_edge_append.json"),
        "(a)-[e]->(b)",
    );
    assert_eq!(m.branches.len(), 4);
    let tables: Vec<Vec<&str>> = m
        .branches
        .iter()
        .map(|b| b.scans.iter().map(|s| s.element_table.as_str()).collect())
        .collect();
    assert_eq!(
        tables,
        vec![
            vec!["person", "knows", "person"],
            vec!["person", "likes", "post"],
            vec!["person", "works_at", "company"],
            vec!["post", "tagged", "tag"],
        ]
    );
    // The per-branch aliases follow PostgreSQL's global numbering.
    let aliases: Vec<&str> = m
        .branches
        .iter()
        .map(|b| b.scans[0].plan_alias.as_str())
        .collect();
    assert_eq!(aliases, vec!["person", "person_2", "person_3", "post_1"]);
    assert!(
        m.branches
            .iter()
            .all(|b| b.hops.len() == 1 && b.hops[0].joins.len() == 2)
    );
    assert!(m.unmatched_scans.is_empty());
    // Estimated plan: no actual rows, so no misestimate.
    assert!(m.worst_hop().is_none());
}

#[test]
fn reverse_edge_and_repeated_label_map_in_pattern_order() {
    let m = mapping(
        include_str!("fixtures/co_likers_analyze.json"),
        "(p IS \"Person\" WHERE p.id = 5)-[l IS \"Likes\"]->(x IS \"Post\")<-[l2 IS \"Likes\"]-(q IS \"Person\")",
    );
    let b = &m.branches[0];
    let by_var = |v: &str| {
        let el = m
            .elements
            .iter()
            .find(|e| e.variable.as_deref() == Some(v))
            .unwrap();
        b.scans
            .iter()
            .find(|s| s.element == el.index)
            .unwrap()
            .plan_alias
            .clone()
    };
    assert_eq!(by_var("p"), "person");
    assert_eq!(by_var("l"), "likes");
    assert_eq!(by_var("x"), "post");
    assert_eq!(by_var("l2"), "likes_1");
    assert_eq!(by_var("q"), "person_1");
    // `<-[l2]-(q)`: q is the source of the second hop.
    let hop = &b.hops[1];
    assert_eq!(
        m.elements[hop.source_element.unwrap()].variable.as_deref(),
        Some("q")
    );
    assert_eq!(
        m.elements[hop.destination_element.unwrap()]
            .variable
            .as_deref(),
        Some("x")
    );
}

#[test]
fn plans_without_graph_scans_map_to_nothing() {
    let plan = parse_pg_explain_json(
        r#"[{"Plan": {"Node Type": "Seq Scan", "Relation Name": "other", "Total Cost": 1.0, "Plan Rows": 1}}]"#,
    )
    .unwrap();
    let m = map_plan(&plan, &parse_pgq_pattern("(a)-[e]->(b)").pattern, &social());
    assert_eq!(m.branches.len(), 1);
    assert!(m.branches[0].scans.is_empty());
    assert!(m.branches[0].hops[0].joins.is_empty());
    assert!(m.worst_hop().is_none());
    let empty = map_plan(
        &crate::plans::model::ExecutionPlan::default(),
        &parse_pgq_pattern("(a)").pattern,
        &social(),
    );
    assert!(empty.branches.is_empty());
}
