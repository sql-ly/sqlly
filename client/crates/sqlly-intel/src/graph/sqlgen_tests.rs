//! Tests for the default (SQL/PGQ + relational) SQL generation.

use super::*;
use serde_json::Value;
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::GraphDialect;
use sqlly_lang::graph::model::sample_social_graph;
use sqlly_lang::sqlmodel::Dialect;

fn pg() -> &'static dyn GraphEngine {
    graph_engine(GraphTarget::Native(GraphDialect::PgPgq))
}

#[test]
fn pgq_create_property_graph() {
    let ddl = pg().create_graph_ddl(&sample_social_graph()).unwrap();
    let expected = "CREATE PROPERTY GRAPH social
  VERTEX TABLES (
    person KEY (id) LABEL \"Person\" PROPERTIES (id, name, age),
    company KEY (id) LABEL \"Company\" PROPERTIES (id, name),
    post KEY (id) LABEL \"Post\" PROPERTIES (id, title, created_at),
    tag KEY (id) LABEL \"Tag\" PROPERTIES (id, name)
  )
  EDGE TABLES (
    knows KEY (id)
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (other_person_id) REFERENCES person (id)
      LABEL \"Knows\" PROPERTIES (since),
    works_at KEY (id)
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (company_id) REFERENCES company (id)
      LABEL \"WorksAt\" PROPERTIES (role),
    likes KEY (id)
      SOURCE KEY (person_id) REFERENCES person (id)
      DESTINATION KEY (post_id) REFERENCES post (id)
      LABEL \"Likes\" PROPERTIES (at),
    tagged KEY (id)
      SOURCE KEY (post_id) REFERENCES post (id)
      DESTINATION KEY (tag_id) REFERENCES tag (id)
      LABEL \"Tagged\" NO PROPERTIES
  )";
    assert_eq!(ddl, expected);
    assert_eq!(
        pg().drop_graph_ddl(&sample_social_graph()).unwrap(),
        "DROP PROPERTY GRAPH social"
    );
}

#[test]
fn invalid_models_are_rejected() {
    let mut g = sample_social_graph();
    g.edge_tables[0].connections[0].source.vertex = "ghost".into();
    assert!(matches!(
        pg().create_graph_ddl(&g),
        Err(GraphGenError::InvalidModel(_))
    ));
}

#[test]
fn relational_targets_have_no_graph_ddl() {
    let e = graph_engine(GraphTarget::Relational(Dialect::MySql));
    assert_eq!(
        e.create_graph_ddl(&sample_social_graph()),
        Err(GraphGenError::Unsupported)
    );
}

#[test]
fn expand_round_trips_through_extraction() {
    let g = sample_social_graph();
    let req = ExpandRequest {
        vertex_table: "person".into(),
        key: vec![Value::from(1)],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec!["WorksAt".into()],
        limit: 25,
    };
    let qs = pg().expand_queries(&g, &req).unwrap();
    assert_eq!(qs.len(), 1);
    assert_eq!(
        qs[0].sql,
        "SELECT e.id AS e__id, e.person_id AS e__person_id, e.company_id AS e__company_id, e.role AS e__role, n.id AS n__id, n.name AS n__name FROM works_at e JOIN company n ON n.id = e.company_id WHERE e.person_id = 1 LIMIT 25"
    );
    // Simulate the engine's answer and extract.
    let columns: Vec<ResultColumn> = [
        "e__id",
        "e__person_id",
        "e__company_id",
        "e__role",
        "n__id",
        "n__name",
    ]
    .iter()
    .map(|n| ResultColumn {
        name: n.to_string(),
        data_type: String::new(),
        nullable: true,
    })
    .collect();
    let rows = vec![vec![
        CellValue::I64(70),
        CellValue::I64(1),
        CellValue::I64(9),
        CellValue::String("CTO".into()),
        CellValue::I64(9),
        CellValue::String("Acme".into()),
    ]];
    let r = extract_graph(&columns, &rows, &qs[0].bindings);
    assert!(
        r.node("person:1").is_some(),
        "start node id matches the scheme"
    );
    assert_eq!(
        r.node("company:9").unwrap().properties["name"],
        Value::from("Acme")
    );
    assert_eq!(r.edges[0].source, "person:1");
    assert_eq!(r.edges[0].target, "company:9");
    assert_eq!(r.edges[0].label.as_deref(), Some("WorksAt"));

    let both = pg()
        .expand_queries(
            &g,
            &ExpandRequest {
                direction: ExpandDirection::Both,
                edge_labels: vec![],
                ..req.clone()
            },
        )
        .unwrap();
    // knows (out + in), works_at, likes.
    assert_eq!(both.len(), 4);
    assert!(matches!(
        pg().expand_queries(
            &g,
            &ExpandRequest {
                key: vec![],
                ..req.clone()
            }
        ),
        Err(GraphGenError::KeyArity)
    ));
}

#[test]
fn dialect_specific_limits_and_quoting() {
    let g = sample_social_graph();
    let req = ExpandRequest {
        vertex_table: "post".into(),
        key: vec![Value::from("x'y")],
        direction: ExpandDirection::Outgoing,
        edge_labels: vec![],
        limit: 5,
    };
    let oracle = graph_engine(GraphTarget::Native(GraphDialect::OraclePgq))
        .expand_queries(&g, &req)
        .unwrap();
    assert!(
        oracle[0]
            .sql
            .ends_with("WHERE e.\"post_id\" = 'x''y' FETCH FIRST 5 ROWS ONLY"),
        "{}",
        oracle[0].sql
    );
    let tsql = graph_engine(GraphTarget::Relational(Dialect::SqlServer))
        .expand_queries(&g, &req)
        .unwrap();
    assert!(
        tsql[0].sql.starts_with("SELECT TOP (5) "),
        "{}",
        tsql[0].sql
    );
    assert!(tsql[0].sql.contains("= N'x''y'"));
    let mysql = graph_engine(GraphTarget::Relational(Dialect::MySql));
    assert_eq!(mysql.quote_ident("order"), "`order`");
    assert_eq!(pg().quote_ident("Person"), "\"Person\"");
    assert_eq!(pg().quote_ident("person"), "person");
}

#[test]
fn stats_and_index_advice() {
    let g = sample_social_graph();
    let stats = pg().stats_queries(&g);
    assert!(stats.iter().any(|s| s.kind
        == StatsKind::OrphanCount {
            vertex_table: "tag".into()
        }));
    let degree = stats
        .iter()
        .find(|s| {
            s.kind
                == StatsKind::OutDegreeDistribution {
                    edge_table: "knows".into(),
                }
        })
        .unwrap();
    assert_eq!(
        degree.sql,
        "SELECT d.degree, COUNT(*) AS vertices FROM (SELECT e.person_id, COUNT(*) AS degree FROM knows e GROUP BY e.person_id) d GROUP BY d.degree ORDER BY d.degree"
    );
    let advice = pg().index_advice(
        &g,
        &[ExistingIndex {
            table: sqlly_lang::graph::TableRef::new(None, "knows"),
            columns: vec!["person_id".into(), "other_person_id".into()],
        }],
    );
    assert!(
        !advice
            .iter()
            .any(|a| a.table.name == "knows" && a.columns == ["person_id"])
    );
    assert!(
        advice
            .iter()
            .any(|a| a.ddl == "CREATE INDEX ix_knows_other_person_id ON knows (other_person_id)")
    );
    // person_id appears as a source on three edge tables, each advised once.
    assert_eq!(
        advice.iter().filter(|a| a.columns == ["person_id"]).count(),
        2
    );
}
