//! Hermetic tests for the Oracle SQL/PGQ engine module. Catalog rows are the
//! ones Oracle AI Database 26ai Free (23.26.4) returned for the graphs in
//! `crates/sqlly-engines/tests/graph_oracle_live.rs`.

use super::catalog::*;
use super::compat::{OracleIssueKind, graph_table_issues, pattern_issues};
use super::fk::{
    FK_COLUMNS_QUERY_ID, FK_FKS_QUERY_ID, FK_PKS_QUERY_ID, draft_graph, parse_fk_catalog,
};
use super::results::{extract_graph, parse_element_id, singleton_variables, with_element_ids};
use super::*;
use crate::graph::registry::graph_engine;
use crate::graph::sqlgen::{ExpandDirection, IndexReason, StatsKind};
use serde_json::Value;
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::pattern::{VariableKind, parse_pgq_pattern};
use sqlly_lang::graph::{GraphFeature, GraphProbe, TableRef, resolve_graph_profile};
use sqlly_lang::sqlmodel::DatabaseType;

fn cols(names: &[&str]) -> Vec<ResultColumn> {
    names
        .iter()
        .map(|n| ResultColumn {
            name: n.to_ascii_uppercase(),
            data_type: "varchar2".into(),
            nullable: true,
        })
        .collect()
}

fn s(v: &str) -> CellValue {
    if v == "NULL" {
        CellValue::Null
    } else {
        CellValue::String(v.to_string())
    }
}

fn rows(data: &[&[&str]]) -> Vec<Vec<CellValue>> {
    data.iter()
        .map(|r| r.iter().map(|c| s(c)).collect())
        .collect()
}

struct Set {
    id: &'static str,
    columns: Vec<ResultColumn>,
    rows: Vec<Vec<CellValue>>,
}

impl Set {
    fn new(id: &'static str, names: &[&str], data: &[&[&str]]) -> Self {
        Self {
            id,
            columns: cols(names),
            rows: rows(data),
        }
    }
    fn result(&self) -> CatalogResult<'_> {
        CatalogResult {
            id: self.id,
            columns: &self.columns,
            rows: &self.rows,
        }
    }
}

/// The SOCIAL and G3 graphs as the live catalog reports them.
fn social_sets() -> Vec<Set> {
    vec![
        Set::new(
            GRAPHS_QUERY_ID,
            &["owner", "graph_name", "graph_mode"],
            &[&["GRAPH", "G3", "TRUSTED"], &["GRAPH", "SOCIAL", "TRUSTED"]],
        ),
        Set::new(
            ELEMENTS_QUERY_ID,
            &[
                "owner",
                "graph_name",
                "element_name",
                "element_kind",
                "object_owner",
                "object_name",
            ],
            &[
                &["GRAPH", "G3", "CV", "VERTEX", "GRAPH", "CV"],
                &["GRAPH", "G3", "CE", "EDGE", "GRAPH", "CE"],
                &["GRAPH", "SOCIAL", "ORG", "VERTEX", "GRAPH", "COMPANIES"],
                &["GRAPH", "SOCIAL", "PERSONS", "VERTEX", "GRAPH", "PERSONS"],
                &["GRAPH", "SOCIAL", "KNOWS", "EDGE", "GRAPH", "KNOWS"],
                &["GRAPH", "SOCIAL", "WORKS_AT", "EDGE", "GRAPH", "WORKS_AT"],
            ],
        ),
        Set::new(
            LABELS_QUERY_ID,
            &["owner", "graph_name", "element_name", "label_name"],
            &[
                &["GRAPH", "G3", "CE", "CE"],
                &["GRAPH", "G3", "CV", "CV"],
                &["GRAPH", "SOCIAL", "KNOWS", "KNOWS"],
                &["GRAPH", "SOCIAL", "ORG", "COMPANY"],
                &["GRAPH", "SOCIAL", "PERSONS", "HUMAN"],
                &["GRAPH", "SOCIAL", "PERSONS", "PERSON"],
                &["GRAPH", "SOCIAL", "WORKS_AT", "WORKS_AT"],
            ],
        ),
        Set::new(
            LABEL_PROPS_QUERY_ID,
            &[
                "owner",
                "graph_name",
                "label_name",
                "property_name",
                "data_type",
                "property_order",
            ],
            &[
                &["GRAPH", "G3", "CV", "TOT", "NUMBER", "3"],
                &["GRAPH", "G3", "CV", "NM", "VARCHAR2", "1"],
                &["GRAPH", "G3", "CV", "UNM", "VARCHAR2", "2"],
                &["GRAPH", "SOCIAL", "COMPANY", "CID", "NUMBER", "1"],
                &["GRAPH", "SOCIAL", "COMPANY", "TITLE", "VARCHAR2", "2"],
                &["GRAPH", "SOCIAL", "HUMAN", "NAME", "VARCHAR2", "1"],
                &["GRAPH", "SOCIAL", "KNOWS", "SINCE", "NUMBER", "1"],
                &["GRAPH", "SOCIAL", "PERSON", "ID", "NUMBER", "1"],
                &["GRAPH", "SOCIAL", "PERSON", "NAME", "VARCHAR2", "2"],
                &["GRAPH", "SOCIAL", "PERSON", "AGE", "NUMBER", "3"],
                &["GRAPH", "SOCIAL", "WORKS_AT", "Role", "VARCHAR2", "1"],
            ],
        ),
        Set::new(
            PROP_DEFS_QUERY_ID,
            &[
                "owner",
                "graph_name",
                "element_name",
                "property_name",
                "column_name",
                "column_expr",
            ],
            &[
                &["GRAPH", "G3", "CV", "NM", "NM", "NULL"],
                &["GRAPH", "G3", "CV", "UNM", "NULL", "UPPER(\"NM\")"],
                &["GRAPH", "G3", "CV", "TOT", "NULL", "\"ZB\"+\"YA\""],
                &["GRAPH", "SOCIAL", "KNOWS", "SINCE", "SINCE", "NULL"],
                &["GRAPH", "SOCIAL", "ORG", "CID", "CID", "NULL"],
                &["GRAPH", "SOCIAL", "ORG", "TITLE", "CNAME", "NULL"],
                &["GRAPH", "SOCIAL", "PERSONS", "AGE", "AGE", "NULL"],
                &["GRAPH", "SOCIAL", "PERSONS", "ID", "ID", "NULL"],
                &["GRAPH", "SOCIAL", "PERSONS", "NAME", "NAME", "NULL"],
                &["GRAPH", "SOCIAL", "WORKS_AT", "Role", "Role", "NULL"],
            ],
        ),
        Set::new(
            KEYS_QUERY_ID,
            &["owner", "graph_name", "element_name", "column_name", "ord"],
            // Sorted by name, then by ROWNUM: CV's key is (ZB, YA).
            &[
                &["GRAPH", "G3", "CE", "EID", "8"],
                &["GRAPH", "G3", "CV", "YA", "7"],
                &["GRAPH", "G3", "CV", "ZB", "6"],
                &["GRAPH", "SOCIAL", "KNOWS", "KID", "3"],
                &["GRAPH", "SOCIAL", "ORG", "CID", "2"],
                &["GRAPH", "SOCIAL", "PERSONS", "ID", "1"],
                &["GRAPH", "SOCIAL", "WORKS_AT", "WID", "4"],
            ],
        ),
        Set::new(
            EDGE_RELS_QUERY_ID,
            &[
                "owner",
                "graph_name",
                "edge_tab_name",
                "vertex_tab_name",
                "edge_end",
                "edge_col_name",
                "vertex_col_name",
                "ord",
            ],
            &[
                &["GRAPH", "G3", "CE", "CV", "DESTINATION", "D1", "YA", "8"],
                &["GRAPH", "G3", "CE", "CV", "SOURCE", "S2", "ZB", "5"],
                &["GRAPH", "G3", "CE", "CV", "SOURCE", "S1", "YA", "6"],
                &["GRAPH", "G3", "CE", "CV", "DESTINATION", "D2", "ZB", "7"],
                &[
                    "GRAPH",
                    "SOCIAL",
                    "KNOWS",
                    "PERSONS",
                    "DESTINATION",
                    "DST",
                    "ID",
                    "4",
                ],
                &[
                    "GRAPH", "SOCIAL", "KNOWS", "PERSONS", "SOURCE", "SRC", "ID", "3",
                ],
                &[
                    "GRAPH", "SOCIAL", "WORKS_AT", "PERSONS", "SOURCE", "PID", "ID", "1",
                ],
                &[
                    "GRAPH",
                    "SOCIAL",
                    "WORKS_AT",
                    "ORG",
                    "DESTINATION",
                    "CID",
                    "CID",
                    "2",
                ],
            ],
        ),
    ]
}

fn load() -> Vec<PropertyGraph> {
    let sets = social_sets();
    let results: Vec<_> = sets.iter().map(Set::result).collect();
    OraclePgqGraph.parse_graphs(&results).unwrap()
}

fn social() -> PropertyGraph {
    load().into_iter().find(|g| g.name == "SOCIAL").unwrap()
}

fn engine() -> &'static dyn crate::graph::registry::GraphEngine {
    graph_engine(GraphTarget::Native(GraphDialect::OraclePgq))
}

#[test]
fn probe_and_gating() {
    let sets = [
        Set::new(PROBE_QUERY_ID, &["server_version"], &[&["23.26.4.0.0"]]),
        Set::new(PRIVS_QUERY_ID, &["can_create"], &[&["1"]]),
    ];
    let results: Vec<_> = sets.iter().map(Set::result).collect();
    let probe = parse_probe(&results);
    assert_eq!(probe.major, Some(23));
    assert!(probe.supports_sql_pgq());
    assert!(probe.can_create_graph);
    let profile = resolve_graph_profile(
        DatabaseType::Oracle,
        &GraphProbe {
            server_version: probe.server_version.as_deref(),
            extensions: &[],
        },
    );
    assert_eq!(profile.primary(), Some(GraphDialect::OraclePgq));
    for f in [
        GraphFeature::Grammar,
        GraphFeature::PatternIntelliSense,
        GraphFeature::SchemaTree,
        GraphFeature::GenerateFromForeignKeys,
        GraphFeature::ResultGraphView,
        GraphFeature::ExpandOnDoubleClick,
        GraphFeature::CrossEngine,
        GraphFeature::IndexAdvisor,
        GraphFeature::StatsPanel,
    ] {
        assert!(profile.supports(f), "{f:?}");
    }

    // 19c: no SQL/PGQ, CTE fallback only.
    let old = [
        Set::new(PROBE_QUERY_ID, &["server_version"], &[&["19.3.0.0.0"]]),
        Set::new(PRIVS_QUERY_ID, &["can_create"], &[&["0"]]),
    ];
    let results: Vec<_> = old.iter().map(Set::result).collect();
    let probe = parse_probe(&results);
    assert!(!probe.supports_sql_pgq());
    assert!(!probe.can_create_graph);
    let profile = resolve_graph_profile(
        DatabaseType::Oracle,
        &GraphProbe {
            server_version: probe.server_version.as_deref(),
            extensions: &[],
        },
    );
    assert!(!profile.has_native_graph());
    assert!(!profile.supports(GraphFeature::SchemaTree));
    assert!(profile.supports(GraphFeature::CteRewrite));
}

#[test]
fn probe_queries_are_the_two_probes() {
    let ids: Vec<String> = OraclePgqGraph
        .probe_queries()
        .into_iter()
        .map(|q| q.id)
        .collect();
    assert_eq!(ids, vec![PROBE_QUERY_ID, PRIVS_QUERY_ID]);
}

#[test]
fn list_queries_filter_by_owner() {
    let current = OraclePgqGraph.list_graphs_queries();
    assert_eq!(current.len(), 7);
    assert!(
        current
            .iter()
            .all(|q| q.text.contains("SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')"))
    );
    let hr = list_graphs_queries_for_owner(Some("H'R"));
    assert!(hr.iter().all(|q| q.text.contains("owner = 'H''R'")));
    let keys = hr.iter().find(|q| q.id == KEYS_QUERY_ID).unwrap();
    assert!(keys.text.contains("ROWNUM AS ord"), "{}", keys.text);
    // LONG column must not be sorted on.
    let defs = hr.iter().find(|q| q.id == PROP_DEFS_QUERY_ID).unwrap();
    assert!(!defs.text.to_ascii_uppercase().contains("ORDER BY"));
}

#[test]
fn parses_graphs_elements_labels_properties() {
    let graphs = load();
    assert_eq!(
        graphs.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(),
        vec!["G3", "SOCIAL"]
    );
    let g = social();
    assert_eq!(g.schema.as_deref(), Some("GRAPH"));
    assert_eq!(g.dialect, Some(GraphDialect::OraclePgq));
    assert!(g.validate().is_empty(), "{:?}", g.validate());

    let org = g.vertex("ORG").unwrap();
    assert_eq!(org.table, TableRef::new(Some("GRAPH"), "COMPANIES"));
    assert_eq!(org.key, vec!["CID"]);
    assert_eq!(org.labels[0].name, "COMPANY");
    let title = &org.labels[0].properties[1];
    assert_eq!(title.name, "TITLE");
    assert_eq!(title.expression.as_deref(), Some("CNAME"));
    assert_eq!(title.data_type.as_deref(), Some("VARCHAR2"));

    let persons = g.vertex("PERSONS").unwrap();
    let labels: Vec<_> = persons.labels.iter().map(|l| l.name.as_str()).collect();
    assert_eq!(labels, vec!["HUMAN", "PERSON"]);
    let person_props: Vec<_> = persons.labels[1]
        .properties
        .iter()
        .map(|p| p.name.as_str())
        .collect();
    assert_eq!(person_props, vec!["ID", "NAME", "AGE"]);
    assert!(
        persons.labels[1]
            .properties
            .iter()
            .all(|p| p.expression.is_none())
    );

    let works = g.edge("WORKS_AT").unwrap();
    let c = &works.connections[0];
    assert_eq!(c.source.vertex, "PERSONS");
    assert_eq!(c.source.edge_columns, vec!["PID"]);
    assert_eq!(c.destination.vertex, "ORG");
    assert_eq!(c.destination.edge_columns, vec!["CID"]);
    assert_eq!(c.destination.vertex_columns, vec!["CID"]);
    assert_eq!(works.labels[0].properties[0].name, "Role");

    // Feature 2: edge labels valid between vertex labels.
    assert_eq!(
        g.edge_labels_between(Some("PERSON"), Some("COMPANY")),
        vec!["WORKS_AT"]
    );
    assert_eq!(
        g.edge_labels_between(Some("human"), Some("person")),
        vec!["KNOWS"]
    );
}

#[test]
fn composite_keys_keep_definition_order() {
    let g3 = load().into_iter().find(|g| g.name == "G3").unwrap();
    let cv = g3.vertex("CV").unwrap();
    assert_eq!(cv.key, vec!["ZB", "YA"]);
    let props = &cv.labels[0].properties;
    assert_eq!(
        props.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        vec!["NM", "UNM", "TOT"]
    );
    assert_eq!(props[1].expression.as_deref(), Some("UPPER(\"NM\")"));
    let ce = g3.edge("CE").unwrap();
    assert_eq!(ce.key, vec!["EID"]);
    let c = &ce.connections[0];
    assert_eq!(c.source.edge_columns, vec!["S2", "S1"]);
    assert_eq!(c.source.vertex_columns, vec!["ZB", "YA"]);
    assert_eq!(c.destination.edge_columns, vec!["D2", "D1"]);
    assert!(g3.validate().is_empty());
}

#[test]
fn missing_required_results_error() {
    let sets = social_sets();
    let results: Vec<_> = sets.iter().skip(1).map(Set::result).collect();
    assert!(matches!(
        OraclePgqGraph.parse_graphs(&results),
        Err(GraphCatalogError::MissingResult(_))
    ));
    // Only graphs + elements: still parses, without labels.
    let results: Vec<_> = sets.iter().take(2).map(Set::result).collect();
    let graphs = OraclePgqGraph.parse_graphs(&results).unwrap();
    assert_eq!(graphs.len(), 2);
    assert!(graphs[1].vertex_tables.iter().all(|v| v.labels.is_empty()));
}

#[test]
fn create_and_drop_ddl_round_trip_the_catalog() {
    let ddl = engine().create_graph_ddl(&social()).unwrap();
    let expected = "CREATE PROPERTY GRAPH GRAPH.SOCIAL
  VERTEX TABLES (
    GRAPH.COMPANIES AS ORG KEY (CID) LABEL COMPANY PROPERTIES (CID, CNAME AS TITLE),
    GRAPH.PERSONS KEY (ID) LABEL HUMAN PROPERTIES (NAME) LABEL PERSON PROPERTIES (ID, NAME, AGE)
  )
  EDGE TABLES (
    GRAPH.KNOWS KEY (KID)
      SOURCE KEY (SRC) REFERENCES PERSONS (ID)
      DESTINATION KEY (DST) REFERENCES PERSONS (ID)
      LABEL KNOWS PROPERTIES (SINCE),
    GRAPH.WORKS_AT KEY (WID)
      SOURCE KEY (PID) REFERENCES PERSONS (ID)
      DESTINATION KEY (CID) REFERENCES ORG (CID)
      LABEL WORKS_AT PROPERTIES (\"Role\")
  )";
    assert_eq!(ddl, expected);
    assert_eq!(
        engine().drop_graph_ddl(&social()).unwrap(),
        "DROP PROPERTY GRAPH GRAPH.SOCIAL"
    );
}

#[test]
fn expand_reads_computed_properties_through_inline_views() {
    let g = social();
    let req = ExpandRequest {
        vertex_table: "PERSONS".into(),
        key: vec![Value::from(1)],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec![],
        limit: 25,
    };
    let qs = engine().expand_queries(&g, &req).unwrap();
    assert_eq!(qs.len(), 2);
    // KNOWS -> PERSONS: no computed properties, plain tables.
    assert_eq!(
        qs[0].sql,
        "SELECT e.KID AS \"e__KID\", e.SRC AS \"e__SRC\", e.DST AS \"e__DST\", e.SINCE AS \"e__SINCE\", \
         n.ID AS \"n__ID\", n.NAME AS \"n__NAME\", n.AGE AS \"n__AGE\" \
         FROM GRAPH.KNOWS e JOIN GRAPH.PERSONS n ON n.ID = e.DST WHERE e.SRC = 1 FETCH FIRST 25 ROWS ONLY"
    );
    // WORKS_AT -> ORG: TITLE is CNAME.
    assert_eq!(
        qs[1].sql,
        "SELECT e.WID AS \"e__WID\", e.PID AS \"e__PID\", e.CID AS \"e__CID\", e.\"Role\" AS \"e__Role\", \
         n.CID AS \"n__CID\", n.TITLE AS \"n__TITLE\" \
         FROM GRAPH.WORKS_AT e JOIN (SELECT CID, CNAME AS TITLE FROM GRAPH.COMPANIES) n \
         ON n.CID = e.CID WHERE e.PID = 1 FETCH FIRST 25 ROWS ONLY"
    );
    let b = &qs[1].bindings.elements;
    assert_eq!(b[1].scope, "ORG");
    assert_eq!(b[2].endpoints, Some(("start".into(), "n".into())));

    // Incoming from ORG.
    let req = ExpandRequest {
        vertex_table: "ORG".into(),
        key: vec![Value::from(10)],
        direction: ExpandDirection::Incoming,
        edge_labels: vec!["works_at".into()],
        limit: 5,
    };
    let qs = engine().expand_queries(&g, &req).unwrap();
    assert_eq!(qs.len(), 1);
    assert!(qs[0].sql.contains("WHERE e.CID = 10"), "{}", qs[0].sql);
    assert_eq!(
        qs[0].bindings.elements[2].endpoints,
        Some(("n".into(), "start".into()))
    );

    // Composite key with expressions on the far side.
    let g3 = load().into_iter().find(|g| g.name == "G3").unwrap();
    let req = ExpandRequest {
        vertex_table: "CV".into(),
        key: vec![Value::from(1), Value::from(2)],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec![],
        limit: 10,
    };
    let qs = engine().expand_queries(&g3, &req).unwrap();
    assert_eq!(qs.len(), 1);
    assert!(
        qs[0].sql.contains(
            "JOIN (SELECT ZB, YA, NM, UPPER(\"NM\") AS UNM, \"ZB\"+\"YA\" AS TOT FROM GRAPH.CV) n \
             ON n.ZB = e.D2 AND n.YA = e.D1 WHERE e.S2 = 1 AND e.S1 = 2"
        ),
        "{}",
        qs[0].sql
    );

    assert!(matches!(
        engine().expand_queries(
            &g3,
            &ExpandRequest {
                key: vec![Value::from(1)],
                ..req
            }
        ),
        Err(GraphGenError::KeyArity)
    ));
}

#[test]
fn expand_results_merge_with_graph_table_ids() {
    // The node an expand produces and the node VERTEX_ID yields share an id.
    let g = social();
    let req = ExpandRequest {
        vertex_table: "PERSONS".into(),
        key: vec![Value::from(1)],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec!["KNOWS".into()],
        limit: 25,
    };
    let q = &engine().expand_queries(&g, &req).unwrap()[0];
    let columns = cols(&[
        "e__KID", "e__SRC", "e__DST", "e__SINCE", "n__ID", "n__NAME", "n__AGE",
    ]);
    let data = vec![vec![
        CellValue::I64(100),
        CellValue::I64(1),
        CellValue::I64(2),
        CellValue::I64(2020),
        CellValue::I64(2),
        CellValue::String("Bob".into()),
        CellValue::I64(40),
    ]];
    let expanded = crate::graph::result::extract_graph(&columns, &data, &q.bindings);
    let ids: Vec<_> = expanded.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["PERSONS:1", "PERSONS:2"]);
    assert_eq!(expanded.edges[0].id, "KNOWS:100");

    let oracle_id = parse_element_id(
        r#"{"GRAPH_OWNER":"GRAPH","GRAPH_NAME":"SOCIAL","ELEM_TABLE":"PERSONS","KEY_VALUE":{"ID":2}}"#,
    )
    .unwrap();
    assert_eq!(oracle_id.node_id(), "PERSONS:2");
}

#[test]
fn stats_queries_run_on_oracle_syntax() {
    let qs = engine().stats_queries(&social());
    let hubs = qs
        .iter()
        .find(|q| {
            q.kind
                == StatsKind::TopHubs {
                    edge_table: "KNOWS".into(),
                }
        })
        .unwrap();
    assert_eq!(
        hubs.sql,
        "SELECT e.SRC, COUNT(*) AS degree FROM GRAPH.KNOWS e GROUP BY e.SRC ORDER BY COUNT(*) DESC FETCH FIRST 10 ROWS ONLY"
    );
    let orphans = qs
        .iter()
        .find(|q| {
            q.kind
                == StatsKind::OrphanCount {
                    vertex_table: "ORG".into(),
                }
        })
        .unwrap();
    assert_eq!(
        orphans.sql,
        "SELECT COUNT(*) AS orphans FROM GRAPH.COMPANIES v WHERE NOT EXISTS (SELECT 1 FROM GRAPH.WORKS_AT x WHERE x.CID = v.CID)"
    );
    assert!(qs.iter().all(|q| !q.sql.contains(" LIMIT ")));
}

#[test]
fn index_advice_uses_oracle_names_and_existing_indexes() {
    let g = social();
    let sets = [Set::new(
        INDEXES_QUERY_ID,
        &[
            "index_owner",
            "index_name",
            "table_owner",
            "table_name",
            "column_name",
            "column_position",
        ],
        &[
            &["GRAPH", "SYS_C001", "GRAPH", "PERSONS", "ID", "1"],
            &["GRAPH", "SYS_C002", "GRAPH", "COMPANIES", "CID", "1"],
            &["GRAPH", "SYS_C003", "GRAPH", "KNOWS", "KID", "1"],
            &["GRAPH", "SYS_C004", "GRAPH", "WORKS_AT", "WID", "1"],
            &["GRAPH", "KNOWS_SRC_DST", "GRAPH", "KNOWS", "SRC", "1"],
            &["GRAPH", "KNOWS_SRC_DST", "GRAPH", "KNOWS", "DST", "2"],
        ],
    )];
    let results: Vec<_> = sets.iter().map(Set::result).collect();
    let existing = parse_existing_indexes(&results);
    assert_eq!(existing.len(), 5);
    assert_eq!(existing[4].columns, vec!["SRC", "DST"]);
    let advice = engine().index_advice(&g, &existing);
    let ddl: Vec<_> = advice.iter().map(|a| a.ddl.as_str()).collect();
    assert_eq!(
        ddl,
        vec![
            "CREATE INDEX IX_KNOWS_DST ON GRAPH.KNOWS (DST)",
            "CREATE INDEX IX_WORKS_AT_PID ON GRAPH.WORKS_AT (PID)",
            "CREATE INDEX IX_WORKS_AT_CID ON GRAPH.WORKS_AT (CID)",
        ]
    );
    assert_eq!(advice[0].reason, IndexReason::EdgeDestination);

    // A vertex KEY that is not indexed is advised too.
    let existing: Vec<_> = existing
        .into_iter()
        .filter(|ix| ix.table.name != "COMPANIES")
        .collect();
    let advice = engine().index_advice(&g, &existing);
    let vk = advice
        .iter()
        .find(|a| a.reason == IndexReason::VertexKey)
        .unwrap();
    assert_eq!(
        vk.ddl,
        "CREATE INDEX IX_COMPANIES_CID ON GRAPH.COMPANIES (CID)"
    );

    let q = existing_indexes_query(&g);
    assert!(
        q.text
            .contains("(table_owner = 'GRAPH' AND table_name = 'KNOWS')")
    );
    assert!(
        q.text
            .contains("ORDER BY table_owner, table_name, index_name, column_position")
    );
}

#[test]
fn index_names_fit_oracle_limit() {
    let long = "T".repeat(200);
    let name = sqlgen::index_name(&long, &["a b".into()]);
    assert_eq!(name.len(), sqlgen::MAX_IDENT_BYTES);
    assert!(name.starts_with("IX_TTT"));
    assert_eq!(
        sqlgen::index_name("knows", &["src".into(), "dst".into()]),
        "IX_KNOWS_SRC_DST"
    );
}

fn kinds(sql: &str) -> Vec<OracleIssueKind> {
    graph_table_issues(sql)
        .into_iter()
        .map(|i| i.kind)
        .collect()
}

#[test]
fn compat_flags_each_unsupported_construct() {
    use OracleIssueKind::*;
    let cases: &[(&str, &[OracleIssueKind])] = &[
        ("(a:person)", &[ColonLabel]),
        ("(a IS !company)", &[NegatedLabel]),
        ("(a IS %)", &[WildcardLabel]),
        ("(a IS person)-[e IS knows]->*(b)", &[UnboundedQuantifier]),
        ("(a IS person)-[e IS knows]->+(b)", &[UnboundedQuantifier]),
        (
            "(a IS person)-[e IS knows]->{1,}(b)",
            &[UnboundedQuantifier],
        ),
        ("(a IS person)-[e IS knows]->?(b)", &[QuestionQuantifier]),
        ("(a IS person)~[e IS knows]~(b)", &[UndirectedEdge]),
        ("(a IS person {name: 'Ann'})", &[PropertyMap]),
        ("ANY SHORTEST (a)-[e]->{1,3}(b)", &[PathSearchPrefix]),
        ("TRAIL (a)-[e]->{1,3}(b)", &[PathMode]),
        (
            "(a)-[e IS knows]->(b) | (a)-[f IS works_at]->(b)",
            &[PathAlternation],
        ),
    ];
    for (pattern, want) in cases {
        let sql =
            format!("SELECT * FROM GRAPH_TABLE (social MATCH {pattern} COLUMNS (a.name AS an))");
        assert_eq!(kinds(&sql), *want, "{pattern}");
    }
    assert_eq!(
        kinds("SELECT count(*) FROM GRAPH_TABLE (social MATCH (a IS person))"),
        vec![MissingColumns]
    );
}

#[test]
fn compat_accepts_what_oracle_runs() {
    for pattern in [
        "(a IS person)",
        "(a IS person|company)",
        "(a IS person&human)",
        "(a IS (person|company))",
        "(a IS person)-[e IS knows]-(b IS person)",
        "(a IS person)<-[e IS knows]->(b IS person)",
        "(a IS person)->(b IS person)",
        "(a IS person)-[e IS knows]->{1,3}(b IS person)",
        "(a IS person)-[e IS knows]->{,3}(b IS person)",
        "(a IS person)-[e IS knows]->{0,1}(b IS person)",
        "(a IS person)-[e IS knows]->{2}(b IS person)",
        "p = (a IS person)-[e IS knows]->(b IS person)",
        "(a IS person WHERE a.age > 20)-[e IS knows]->(b)",
        "(a IS person) ((x)-[e IS knows]->(y) WHERE e.since > 2000){1,2} (b IS person)",
        "(a IS person)-[e IS knows]->(b), (b)-[f IS works_at]->(c)",
        "(a IS person)-[e IS knows]->{1,2}(b IS person) ONE ROW PER STEP (v1, e2, v2)",
    ] {
        let sql =
            format!("SELECT * FROM GRAPH_TABLE (social MATCH {pattern} COLUMNS (a.name AS an))");
        assert!(kinds(&sql).is_empty(), "{pattern}: {:?}", kinds(&sql));
    }
}

#[test]
fn compat_spans_point_into_the_statement() {
    let sql = "SELECT * FROM GRAPH_TABLE (g MATCH (a:person)-[e]->+(b) COLUMNS (a.x AS y))";
    let issues = graph_table_issues(sql);
    assert_eq!(issues.len(), 2);
    assert_eq!(issues[0].span.slice(sql), ":person");
    assert_eq!(issues[1].span.slice(sql), "+");
    assert_eq!(issues[1].kind.ora_code(), "ORA-40985");
    assert_eq!(issues[0].kind.key(), "colon_label");
    // A pattern-only call uses pattern-relative spans.
    let text = "(a IS person)-[e]->{1,}(b)";
    let parsed = parse_pgq_pattern(text);
    let i = pattern_issues(&parsed.pattern, text);
    assert_eq!(i[0].span.slice(text), "{1,}");
}

#[test]
fn element_id_rewrite_and_extraction() {
    let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS person)-[e IS knows]->(b IS person) COLUMNS (a.name AS a_name, b.name AS b_name, e.since AS e_since))";
    let rewritten = with_element_ids(sql).unwrap();
    assert!(rewritten.ends_with(
        "e.since AS e_since, JSON_SERIALIZE(VERTEX_ID(a) RETURNING VARCHAR2(4000)) AS \"a__ORAID\", \
         JSON_SERIALIZE(EDGE_ID(e) RETURNING VARCHAR2(4000)) AS \"e__ORAID\", \
         JSON_SERIALIZE(VERTEX_ID(b) RETURNING VARCHAR2(4000)) AS \"b__ORAID\"))"
    ), "{rewritten}");
    // Idempotent.
    assert_eq!(with_element_ids(&rewritten), None);

    let columns = cols(&["a_name", "b_name", "e_since"])
        .into_iter()
        .chain(
            ["a__ORAID", "e__ORAID", "b__ORAID"]
                .iter()
                .map(|n| ResultColumn {
                    name: (*n).to_string(),
                    data_type: "varchar2".into(),
                    nullable: true,
                }),
        )
        .collect::<Vec<_>>();
    let vid = |t: &str, k: &str, v: i64| {
        format!(
            r#"{{"GRAPH_OWNER":"GRAPH","GRAPH_NAME":"SOCIAL","ELEM_TABLE":"{t}","KEY_VALUE":{{"{k}":{v}}}}}"#
        )
    };
    let data = vec![
        vec![
            s("Ann"),
            s("Bob"),
            CellValue::I64(2020),
            CellValue::String(vid("PERSONS", "ID", 1)),
            CellValue::String(vid("KNOWS", "KID", 100)),
            CellValue::String(vid("PERSONS", "ID", 2)),
        ],
        vec![
            s("Ann"),
            s("Cy"),
            CellValue::I64(2021),
            CellValue::String(vid("PERSONS", "ID", 1)),
            CellValue::String(vid("KNOWS", "KID", 101)),
            CellValue::String(vid("PERSONS", "ID", 3)),
        ],
    ];
    let call = &sqlly_lang::graph::locate::find_graph_table_calls(&rewritten)[0];
    let g = social();
    let res = extract_graph(&columns, &data, &call.pattern.pattern, Some(&g));
    let ids: Vec<_> = res.nodes.iter().map(|n| n.id.as_str()).collect();
    assert_eq!(ids, vec!["PERSONS:1", "PERSONS:2", "PERSONS:3"]);
    assert_eq!(res.nodes[0].labels, vec!["HUMAN", "PERSON"]);
    assert_eq!(res.nodes[0].properties["NAME"], Value::from("Ann"));
    assert_eq!(res.nodes[0].rows, vec![0, 1]);
    assert_eq!(res.edges.len(), 2);
    assert_eq!(res.edges[1].id, "KNOWS:101");
    assert_eq!(res.edges[1].source, "PERSONS:1");
    assert_eq!(res.edges[1].target, "PERSONS:3");
    assert_eq!(res.edges[1].label.as_deref(), Some("KNOWS"));
    assert_eq!(res.edges[1].properties["SINCE"], Value::from(2021));

    // Left-pointing edges are oriented by direction.
    let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (b)<-[e]-(a) COLUMNS (a.name AS a_name))";
    let call = &sqlly_lang::graph::locate::find_graph_table_calls(sql)[0];
    let res = extract_graph(&columns, &data[..1], &call.pattern.pattern, None);
    assert_eq!(res.edges[0].source, "PERSONS:1");
    assert_eq!(res.nodes[0].labels, vec!["PERSONS"]);
}

#[test]
fn quantified_variables_get_no_id_column() {
    let p = parse_pgq_pattern("(a IS person)-[e IS knows]->{1,3}(b) ((x)-[f]->(y)){1,2} (c)");
    let vars: Vec<_> = singleton_variables(&p.pattern)
        .into_iter()
        .map(|(v, _)| v)
        .collect();
    assert_eq!(vars, vec!["a", "b", "c"]);
    assert_eq!(
        with_element_ids("SELECT * FROM GRAPH_TABLE (g MATCH (a))"),
        None,
        "no COLUMNS, nothing to extend"
    );
}

#[test]
fn composite_element_ids_keep_key_order() {
    let id = parse_element_id(
        r#"{"GRAPH_OWNER":"GRAPH","GRAPH_NAME":"G3","ELEM_TABLE":"CV","KEY_VALUE":{"ZB":1,"YA":2}}"#,
    )
    .unwrap();
    assert_eq!(id.node_id(), "CV:1|2");
    assert_eq!(id.key[0].0, "ZB");
    // KEY_VALUE is in column order; the graph KEY may differ (live: KEY (ya, zb)).
    let mut g3 = load().into_iter().find(|g| g.name == "G3").unwrap();
    assert_eq!(id.node_id_in(Some(&g3), VariableKind::Vertex), "CV:1|2");
    g3.vertex_tables[0].key = vec!["YA".into(), "ZB".into()];
    assert_eq!(id.node_id_in(Some(&g3), VariableKind::Vertex), "CV:2|1");
    assert_eq!(id.node_id_in(None, VariableKind::Vertex), "CV:1|2");
    assert!(parse_element_id("not json").is_none());
    assert!(parse_element_id(r#"{"id": 1}"#).is_none());
}

fn fk_sets() -> Vec<Set> {
    vec![
        Set::new(
            FK_COLUMNS_QUERY_ID,
            &[
                "owner",
                "table_name",
                "column_name",
                "data_type",
                "column_id",
            ],
            &[
                &["SHOP", "CUSTOMERS", "ID", "NUMBER", "1"],
                &["SHOP", "CUSTOMERS", "NAME", "VARCHAR2", "2"],
                &["SHOP", "ORDERS", "ID", "NUMBER", "1"],
                &["SHOP", "ORDERS", "CUSTOMER_ID", "NUMBER", "2"],
                &["SHOP", "ORDERS", "TOTAL", "NUMBER", "3"],
                &["SHOP", "PRODUCTS", "ID", "NUMBER", "1"],
                &["SHOP", "ORDER_ITEMS", "ORDER_ID", "NUMBER", "1"],
                &["SHOP", "ORDER_ITEMS", "PRODUCT_ID", "NUMBER", "2"],
                &["SHOP", "AUDIT_LOG", "MSG", "VARCHAR2", "1"],
            ],
        ),
        Set::new(
            FK_PKS_QUERY_ID,
            &["table_name", "column_name", "position"],
            &[
                &["CUSTOMERS", "ID", "1"],
                &["ORDERS", "ID", "1"],
                &["PRODUCTS", "ID", "1"],
                &["ORDER_ITEMS", "ORDER_ID", "1"],
                &["ORDER_ITEMS", "PRODUCT_ID", "2"],
            ],
        ),
        Set::new(
            FK_FKS_QUERY_ID,
            &[
                "table_name",
                "constraint_name",
                "column_name",
                "position",
                "r_owner",
                "r_table_name",
                "r_column_name",
            ],
            &[
                &[
                    "ORDERS",
                    "FK_ORD_CUST",
                    "CUSTOMER_ID",
                    "1",
                    "SHOP",
                    "CUSTOMERS",
                    "ID",
                ],
                &[
                    "ORDER_ITEMS",
                    "FK_OI_ORD",
                    "ORDER_ID",
                    "1",
                    "SHOP",
                    "ORDERS",
                    "ID",
                ],
                &[
                    "ORDER_ITEMS",
                    "FK_OI_PROD",
                    "PRODUCT_ID",
                    "1",
                    "SHOP",
                    "PRODUCTS",
                    "ID",
                ],
            ],
        ),
    ]
}

#[test]
fn foreign_keys_draft_a_graph() {
    let sets = fk_sets();
    let results: Vec<_> = sets.iter().map(Set::result).collect();
    let cat = parse_fk_catalog(&results);
    assert_eq!(cat.tables.len(), 5);
    assert_eq!(cat.foreign_keys.len(), 3);
    let g = draft_graph(&cat, Some("SHOP"), "SHOP_GRAPH", &[]);
    assert!(g.validate().is_empty(), "{:?}", g.validate());
    let vertices: Vec<_> = g.vertex_tables.iter().map(|v| v.alias.as_str()).collect();
    assert_eq!(vertices, vec!["CUSTOMERS", "ORDERS", "PRODUCTS"]);
    let edges: Vec<_> = g.edge_tables.iter().map(|e| e.alias.as_str()).collect();
    assert_eq!(edges, vec!["ORDER_ITEMS", "ORDERS_CUSTOMERS"]);
    let ddl = engine().create_graph_ddl(&g).unwrap();
    assert_eq!(
        ddl,
        "CREATE PROPERTY GRAPH SHOP.SHOP_GRAPH
  VERTEX TABLES (
    SHOP.CUSTOMERS KEY (ID) LABEL CUSTOMERS PROPERTIES (ID, NAME),
    SHOP.ORDERS KEY (ID) LABEL ORDERS PROPERTIES (ID, CUSTOMER_ID, TOTAL),
    SHOP.PRODUCTS KEY (ID) LABEL PRODUCTS PROPERTIES (ID)
  )
  EDGE TABLES (
    SHOP.ORDER_ITEMS KEY (ORDER_ID, PRODUCT_ID)
      SOURCE KEY (ORDER_ID) REFERENCES ORDERS (ID)
      DESTINATION KEY (PRODUCT_ID) REFERENCES PRODUCTS (ID)
      LABEL ORDER_ITEMS NO PROPERTIES,
    SHOP.ORDERS AS ORDERS_CUSTOMERS KEY (ID)
      SOURCE KEY (ID) REFERENCES ORDERS (ID)
      DESTINATION KEY (CUSTOMER_ID) REFERENCES CUSTOMERS (ID)
      LABEL ORDERS_CUSTOMERS NO PROPERTIES
  )"
    );

    // Restricting the table set drops edges to tables outside it.
    let g = draft_graph(
        &cat,
        Some("SHOP"),
        "G",
        &["orders".into(), "customers".into()],
    );
    assert_eq!(g.vertex_tables.len(), 2);
    assert_eq!(g.edge_tables.len(), 1);
    assert_eq!(g.edge_tables[0].alias, "ORDERS_CUSTOMERS");
}

#[test]
fn compat_group_variables_and_large_bounds() {
    use OracleIssueKind::*;
    let q = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS person)-[e IS knows]->{1,2}(b IS person) COLUMNS (e.since AS s, a.name AS an))";
    let issues = graph_table_issues(q);
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].kind, GroupVariableInColumns);
    assert_eq!(issues[0].span.slice(q), "e");
    assert_eq!(issues[0].kind.ora_code(), "ORA-40990");
    // Inside an aggregate it is fine; so are look-alike names.
    assert!(kinds("SELECT * FROM GRAPH_TABLE (g MATCH (a)-[e]->{1,2}(b) COLUMNS (COUNT(e.kid) AS hops, LISTAGG(e.since, ',') AS s, a.name AS ae, 'e.x' AS lit))").is_empty());
    assert!(
        kinds(
            "SELECT * FROM GRAPH_TABLE (g MATCH (a) ((x)-[f]->(y)){1,2} (b) COLUMNS (JSON_SERIALIZE(VERTEX_ID(x)) AS v))"
        ) == vec![GroupVariableInColumns]
    );
    let big = kinds("SELECT * FROM GRAPH_TABLE (g MATCH (a)-[e]->{1,100}(b) COLUMNS (a.x AS y))");
    assert_eq!(big, vec![LargeUpperBound]);
    assert!(LargeUpperBound.is_warning());
    assert!(!UnboundedQuantifier.is_warning());
    assert!(
        kinds("SELECT * FROM GRAPH_TABLE (g MATCH (a)-[e]->{1,20}(b) COLUMNS (a.x AS y))")
            .is_empty()
    );
}
