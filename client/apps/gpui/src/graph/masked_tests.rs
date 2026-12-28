//! Values of masked columns in the graph view: in the graph of the result
//! and in what expanding a node adds to it.

use super::*;
use crate::connection::{ConnectionStore, TestStoreGuard};
use gpui::{TestAppContext, VisualTestContext};
use serde_json::{Map, Value, json};
use sqlly_core::{MaskRule, RuleScope};
use sqlly_intel::graph::view::PathStep;
use sqlly_intel::graph::{GraphEdge, GraphNode};
use sqlly_lang::graph::{LabelDef, TableRef, VertexTable};
use sqlly_services::QueryEvent;

const AGE: &str = "SELECT * FROM cypher('g', $$ MATCH (a:Person) RETURN a $$) AS (a agtype)";
const PGQ: &str = "SELECT * FROM GRAPH_TABLE (g MATCH (a IS Person) COLUMNS (a.email AS a_email, a.name AS a_name))";

struct Shown {
    _dir: tempfile::TempDir,
    _store: TestStoreGuard,
    results: Entity<ResultsView>,
    graph: Entity<GraphResultView>,
}

fn text(value: &str) -> CellValue {
    CellValue::String(value.into())
}

fn rule(pattern: &str) -> MaskRule {
    let scope = match pattern.contains('.') {
        true => RuleScope::TableDotColumn,
        false => RuleScope::ColumnName,
    };
    MaskRule {
        pattern: pattern.into(),
        scope,
    }
}

/// The graph of a result of `sql`, on a connection that masks `patterns`.
fn show<'a>(
    sql: &str,
    columns: &[&str],
    row: Vec<CellValue>,
    patterns: &[&str],
    cx: &'a mut TestAppContext,
) -> (Shown, &'a mut VisualTestContext) {
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("connections.json");
    let store = TestStoreGuard::with(ConnectionStore::from_path(path));
    let mut own = ConnectionStore::create_sql_login("X", "x", 1, None, "u", "", true, false);
    own.database_type = sqlly_core::DatabaseType::Postgres;
    own.masking.include = patterns.iter().map(|pattern| rule(pattern)).collect();
    ConnectionStore::global().add(own.clone());
    let (results, cx) = cx.add_window_view(|_window, cx| ResultsView::new(cx));
    let graph = results.update(cx, |view, cx| {
        view.set_query_sql(sql, cx);
        view.set_source_db_types([own.database_type]);
        view.set_masking_sources([&own]);
        view.start_query(cx);
        let column = |name: &&str| ResultColumn {
            name: name.to_string(),
            data_type: String::new(),
            nullable: true,
        };
        let columns = columns.iter().map(column).collect();
        view.handle_event(QueryEvent::ResultSet { index: 0, columns }, cx);
        let rows = vec![row];
        view.handle_event(QueryEvent::Rows { index: 0, rows }, cx);
        view.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
        view.open_graph_panel(0, cx);
        view.graph_panel.as_ref().expect("a graph").view.clone()
    });
    let shown = Shown {
        _dir: dir,
        _store: store,
        results,
        graph,
    };
    (shown, cx)
}

fn vertex(id: u32, label: &str, properties: Value) -> CellValue {
    let vertex = json!({ "id": id, "label": label, "properties": properties });
    text(&format!("{vertex}::vertex"))
}

fn node(id: &str, label: &str, properties: Value) -> GraphNode {
    GraphNode {
        id: id.into(),
        labels: vec![label.into()],
        properties: match properties {
            Value::Object(properties) => properties,
            _ => Map::new(),
        },
        rows: vec![0],
    }
}

/// What expanding `anchor` fetches: `other`, and an edge between them.
fn neighbour(anchor: &str, other: GraphNode, on_edge: Value) -> Vec<(GraphResult, usize)> {
    let mut part = GraphResult::default();
    let Value::Object(properties) = on_edge else {
        panic!("properties")
    };
    part.upsert_edge(GraphEdge {
        id: "edge:9".into(),
        label: Some("KNOWS".into()),
        source: anchor.into(),
        target: other.id.clone(),
        properties,
        rows: vec![0],
    });
    part.upsert_node(other);
    vec![(part, 1)]
}

/// Everything that the view writes about nodes and edges: names on the
/// canvas, the box with the properties and the path cards.
fn written(view: &GraphResultView) -> String {
    let mut all: Vec<String> = view.visuals.iter().map(|v| v.caption.clone()).collect();
    all.extend(
        view.graph
            .nodes
            .iter()
            .map(|n| format!("{:?}", n.properties)),
    );
    all.extend(
        view.graph
            .edges
            .iter()
            .map(|e| format!("{:?}", e.properties)),
    );
    for step in all_chains(&view.graph).into_iter().flat_map(|c| c.steps) {
        all.push(match step {
            PathStep::Node {
                caption,
                properties,
                ..
            } => format!("{caption} {properties:?}"),
            PathStep::Edge { properties, .. } => format!("{properties:?}"),
        });
    }
    all.join("\n")
}

#[gpui::test]
fn masked_graph_expansion_hides_the_values_of_masked_columns(cx: &mut TestAppContext) {
    let row = vec![vertex(1, "Person", json!({ "name": "Eva" }))];
    for (patterns, masked) in [(&[][..], false), (&["email", "salary"][..], true)] {
        let (shown, cx) = show(AGE, &["a"], row.clone(), patterns, cx);
        shown.graph.update(cx, |view, _| {
            let other = json!({
                "email": "ann@x.example",
                "salary": 5200,
                "city": "Oslo",
                "contact": { "email": "ann@y.example", "floor": 3 },
            });
            let other = node("node:2", "Person", other);
            let edge = json!({ "email": "ann@z.example", "since": 2019 });
            view.apply_expansion("node:1", neighbour("node:1", other, edge));
            assert!(view.graph.node("node:2").is_some(), "it is added");
            let written = written(view);
            let sizes = numeric_properties(&view.graph, None);
            assert!(!masked || sizes.is_empty(), "no size");
            for value in ["ann@", "5200"] {
                assert_eq!(!written.contains(value), masked, "{value}: {written}");
            }
            for value in ["Eva", "Oslo", "floor", "2019"] {
                assert!(written.contains(value), "{value}: {written}");
            }
        });
    }
}

#[gpui::test]
fn masked_graph_expansion_follows_a_rule_for_one_table(cx: &mut TestAppContext) {
    let row = vec![vertex(1, "Person", json!({ "name": "Eva" }))];
    let (shown, cx) = show(AGE, &["a"], row, &["Customer.phone"], cx);
    shown.graph.update(cx, |view, _| {
        let customer = node("node:2", "Customer", json!({ "phone": "555-0001" }));
        view.apply_expansion("node:1", neighbour("node:1", customer, json!({})));
        let shop = node("node:3", "Shop", json!({ "phone": "555-0002" }));
        view.apply_expansion("node:1", neighbour("node:1", shop, json!({})));
        let written = written(view);
        assert!(!written.contains("555-0001"), "{written}");
        assert!(written.contains("555-0002"), "another table: {written}");
    });
}

/// The rule names the stored table and the node has only a label. Its key is
/// the masked column, and a node without a name is called by its key.
#[gpui::test]
fn masked_graph_nodes_are_not_called_by_a_masked_key(cx: &mut TestAppContext) {
    let row = vec![text("eva@x.example"), text("Eva")];
    for (patterns, masked) in [(&[][..], false), (&["customers.email"][..], true)] {
        let (shown, cx) = show(PGQ, &["a_email", "a_name"], row.clone(), patterns, cx);
        shown.graph.update(cx, |view, _| {
            let mut model = PropertyGraph::new("g");
            model.vertex_tables.push(VertexTable {
                alias: "person".into(),
                table: TableRef::new(None, "customers"),
                key: vec!["email".into()],
                labels: vec![LabelDef::new("Person", &["email", "name"])],
            });
            view.model = ModelState::Ready(Some(model));
            view.rebuild_graph();
            let first = view.graph.nodes[0].id.clone();
            let other = node("person:ann@x.example", "Person", json!({}));
            view.apply_expansion(&first, neighbour(&first, other, json!({})));
            assert_eq!(view.graph.nodes.len(), 2);
            let written = written(view);
            assert_eq!(!written.contains("ann@"), masked, "{written}");
            assert_eq!(!written.contains("eva@"), masked, "{written}");
            assert!(written.contains("Eva"), "{written}");
        });
    }
}

/// A column masked in this result only is masked in what comes next, too.
#[gpui::test]
fn masked_graph_expansion_keeps_a_mask_of_this_result(cx: &mut TestAppContext) {
    let row = vec![text("eva@x.example"), text("Eva")];
    for masked in [false, true] {
        let (shown, cx) = show(PGQ, &["a_email", "a_name"], row.clone(), &[], cx);
        shown.results.update(cx, |view, cx| {
            if masked {
                view.mask_column_here("a_email", cx);
            }
            view.open_graph_panel(0, cx);
        });
        shown.graph.update(cx, |view, _| {
            let first = view.graph.nodes[0].id.clone();
            let other = json!({ "email": "ann@x.example", "name": "Ann" });
            let other = node("person:7", "Person", other);
            view.apply_expansion(&first, neighbour(&first, other, json!({})));
            let written = written(view);
            assert_eq!(!written.contains("ann@"), masked, "{written}");
            assert!(written.contains("Ann"), "{written}");
        });
    }
}

/// The grid has one column with the whole node in it, so only the graph knows
/// which of its values are masked.
#[gpui::test]
fn masked_graph_of_whole_nodes_hides_their_masked_values(cx: &mut TestAppContext) {
    let properties = json!({ "email": "ann@x.example", "city": "Oslo" });
    let row = vec![vertex(1, "Person", properties)];
    for (patterns, masked) in [(&[][..], false), (&["email"][..], true)] {
        let (shown, cx) = show(AGE, &["a"], row.clone(), patterns, cx);
        shown.graph.read_with(cx, |view, _| {
            let written = written(view);
            assert_eq!(!written.contains("ann@"), masked, "{written}");
            assert!(written.contains("Oslo"), "{written}");
        });
    }
}

#[gpui::test]
fn masked_graph_shows_a_revealed_column(cx: &mut TestAppContext) {
    let row = vec![text("eva@x.example"), text("")];
    let (shown, cx) = show(PGQ, &["a_email", "a_name"], row, &["*email*"], cx);
    let before = shown.graph.read_with(cx, |view, _| written(view));
    assert!(!before.contains("eva@"), "{before}");
    shown.results.update(cx, |view, cx| {
        view.reveal_column(0, 0, cx);
        view.open_graph_panel(0, cx);
    });
    let after = shown.graph.read_with(cx, |view, _| written(view));
    assert!(after.contains("eva@"), "{after}");
}
