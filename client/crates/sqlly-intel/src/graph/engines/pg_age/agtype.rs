//! Apache AGE `agtype` result cells → [`GraphResult`] (features 10 and 11).
//!
//! AGE prints elements as JSON with type annotations
//! (`{"id": 1, "label": "Person", "properties": {…}}::vertex`,
//! `[…]::path`, `2::numeric`) and prints non-finite floats bare (`NaN`,
//! `Infinity`, `-Infinity`), which is not JSON. [`normalize_agtype`] turns
//! any agtype text into strict JSON; [`extract_age_graph`] finds the
//! element columns of a `cypher()` result and builds the graph the result
//! view draws. Expand results go through the same function and merge with
//! [`GraphResult::merge`]: AGE node ids are `node:<graphid>`, so an expanded
//! neighbour lands on the node already on screen.

use std::borrow::Cow;

use serde_json::Value;
use sqlly_core::event::{CellValue, ResultColumn};

use crate::graph::result::{
    GraphNode, GraphResult, JsonElement, ResultBindings, extract_graph, parse_element_json,
};

/// Strict JSON for one agtype value: `::vertex` / `::edge` / `::path` /
/// `::numeric` annotations dropped and bare `NaN` / `Infinity` /
/// `-Infinity` quoted as strings. Returns the input unchanged (borrowed)
/// when there is nothing to fix.
pub fn normalize_agtype(text: &str) -> Cow<'_, str> {
    let b = text.as_bytes();
    if !b.contains(&b':') && !b.contains(&b'N') && !b.contains(&b'I') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    let mut changed = false;
    let mut i = 0;
    let mut copied = 0;
    while i < b.len() {
        match b[i] {
            b'"' => {
                // Skip the string, honouring backslash escapes.
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
            }
            b':' if b.get(i + 1) == Some(&b':') => {
                let mut j = i + 2;
                while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                    j += 1;
                }
                out.push_str(&text[copied..i]);
                copied = j;
                changed = true;
                i = j;
            }
            b'N' | b'I' | b'-' => {
                let word_start = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
                let rest = &text[i..];
                let special = ["-Infinity", "Infinity", "NaN"]
                    .into_iter()
                    .find(|w| rest.starts_with(w));
                match special {
                    Some(w)
                        if word_start
                            && b.get(i + w.len())
                                .is_none_or(|c| !(c.is_ascii_alphanumeric() || *c == b'_')) =>
                    {
                        out.push_str(&text[copied..i]);
                        out.push('"');
                        out.push_str(w);
                        out.push('"');
                        i += w.len();
                        copied = i;
                        changed = true;
                    }
                    _ => i += 1,
                }
            }
            _ => i += 1,
        }
    }
    if !changed {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[copied..]);
    Cow::Owned(out)
}

/// Parse one agtype value (scalar, map, list, vertex, edge or path) as JSON.
pub fn parse_agtype(text: &str) -> Option<Value> {
    let t = text.trim();
    if t.is_empty() {
        return None;
    }
    serde_json::from_str(&normalize_agtype(t)).ok()
}

/// Whether `cell` holds a whole AGE element or path.
pub fn element_kind(cell: &CellValue) -> Option<JsonElement> {
    match cell {
        CellValue::String(s) => parse_element_json(&normalize_agtype(s)),
        _ => None,
    }
}

/// Columns of an AGE result that hold vertices/edges (`json_columns`) or
/// paths / lists of elements (`path_columns`), judged from the first
/// non-null cell of each column among the first `probe_rows` rows.
pub fn age_bindings(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> ResultBindings {
    const PROBE_ROWS: usize = 32;
    let mut b = ResultBindings::default();
    for (i, c) in columns.iter().enumerate() {
        let first = rows
            .iter()
            .take(PROBE_ROWS)
            .filter_map(|r| r.get(i))
            .find(|v| !matches!(v, CellValue::Null));
        match first.and_then(element_kind) {
            Some(JsonElement::Path(_)) => b.path_columns.push(c.name.clone()),
            Some(_) => b.json_columns.push(c.name.clone()),
            None => {}
        }
    }
    b
}

/// The graph drawn for an AGE result: every vertex, edge and path in the
/// element columns. Edges whose endpoints the query did not return
/// (`RETURN e`) get stub nodes so they can still be drawn and expanded.
pub fn extract_age_graph(columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> GraphResult {
    let bindings = age_bindings(columns, rows);
    if bindings.is_empty() {
        return GraphResult::default();
    }
    let bound: Vec<usize> = bindings
        .json_columns
        .iter()
        .chain(&bindings.path_columns)
        .filter_map(|n| columns.iter().position(|c| &c.name == n))
        .collect();
    let needs_fix = rows.iter().any(|r| {
        bound.iter().any(|&i| match r.get(i) {
            Some(CellValue::String(s)) => matches!(normalize_agtype(s), Cow::Owned(_)),
            _ => false,
        })
    });
    let mut graph = if needs_fix {
        let fixed: Vec<Vec<CellValue>> = rows
            .iter()
            .map(|r| {
                r.iter()
                    .enumerate()
                    .map(|(i, c)| match c {
                        CellValue::String(s) if bound.contains(&i) => {
                            CellValue::String(normalize_agtype(s).into_owned())
                        }
                        other => other.clone(),
                    })
                    .collect()
            })
            .collect();
        extract_graph(columns, &fixed, &bindings)
    } else {
        extract_graph(columns, rows, &bindings)
    };
    add_stub_endpoints(&mut graph);
    graph
}

fn add_stub_endpoints(graph: &mut GraphResult) {
    let missing: Vec<(String, Vec<usize>)> = graph
        .edges
        .iter()
        .flat_map(|e| [(&e.source, &e.rows), (&e.target, &e.rows)])
        .filter(|(id, _)| graph.node(id).is_none())
        .map(|(id, rows)| (id.clone(), rows.clone()))
        .collect();
    for (id, rows) in missing {
        graph.upsert_node(GraphNode {
            id,
            labels: Vec::new(),
            properties: serde_json::Map::new(),
            rows,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn col(n: &str) -> ResultColumn {
        ResultColumn {
            name: n.into(),
            data_type: "agtype".into(),
            nullable: true,
        }
    }

    fn s(v: &str) -> CellValue {
        CellValue::String(v.into())
    }

    // Cell text exactly as AGE 1.6 on PostgreSQL 16 prints it.
    const ANN: &str = r#"{"id": 844424930131969, "label": "Person", "properties": {"age": 22, "city": "Austin", "name": "Ann"}}::vertex"#;
    const BOB: &str = r#"{"id": 844424930131970, "label": "Person", "properties": {"age": 29, "city": "Berlin", "name": "Bob"}}::vertex"#;
    const KNOWS: &str = r#"{"id": 1407374883553281, "label": "KNOWS", "end_id": 844424930131970, "start_id": 844424930131969, "properties": {"since": 2011}}::edge"#;

    #[test]
    fn normalizes_annotations_and_non_finite_floats() {
        assert_eq!(
            normalize_agtype(r#"{"x": NaN, "y": [1.0, 2::numeric], "z": -Infinity}"#),
            r#"{"x": "NaN", "y": [1.0, 2], "z": "-Infinity"}"#
        );
        assert_eq!(normalize_agtype("Infinity"), r#""Infinity""#);
        // Inside strings nothing changes.
        assert_eq!(
            normalize_agtype(r#"{"n": "NaN::vertex Infinity"}"#),
            r#"{"n": "NaN::vertex Infinity"}"#
        );
        // Words that merely start with the specials are left alone.
        assert_eq!(
            normalize_agtype(r#"[NaNa, Infinityx]"#),
            r#"[NaNa, Infinityx]"#
        );
        assert!(matches!(normalize_agtype(r#""plain""#), Cow::Borrowed(_)));
        assert!(matches!(normalize_agtype("12"), Cow::Borrowed(_)));
    }

    #[test]
    fn parses_scalars_and_elements() {
        assert_eq!(parse_agtype(r#""Person""#), Some(Value::from("Person")));
        assert_eq!(parse_agtype("2::numeric"), Some(Value::from(2)));
        assert_eq!(parse_agtype("NaN"), Some(Value::from("NaN")));
        assert_eq!(parse_agtype(""), None);
        let v = parse_agtype(ANN).unwrap();
        assert_eq!(v["properties"]["name"], "Ann");
        assert_eq!(v["id"].as_u64(), Some(844424930131969));
        // Truncated text never panics.
        for i in 0..ANN.len() {
            if ANN.is_char_boundary(i) {
                let _ = parse_agtype(&ANN[..i]);
            }
        }
    }

    #[test]
    fn vertex_edge_vertex_rows_become_a_graph() {
        let columns = vec![col("s"), col("e"), col("n")];
        let rows = vec![vec![s(ANN), s(KNOWS), s(BOB)]];
        let b = age_bindings(&columns, &rows);
        assert_eq!(b.json_columns, vec!["s", "e", "n"]);
        let g = extract_age_graph(&columns, &rows);
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.edges[0].source, "node:844424930131969");
        assert_eq!(g.edges[0].target, "node:844424930131970");
        assert_eq!(
            g.node("node:844424930131969").unwrap().labels,
            vec!["Person"]
        );
        assert_eq!(g.degree("node:844424930131969"), (0, 1));
    }

    #[test]
    fn paths_and_non_finite_properties() {
        let path = format!(
            "[{}, {}, {}]::path",
            ANN.replace("\"age\": 22", "\"age\": NaN"),
            KNOWS,
            BOB
        );
        let columns = vec![col("p"), col("name")];
        let rows = vec![vec![s(&path), s(r#""Ann""#)], vec![CellValue::Null, s("1")]];
        let b = age_bindings(&columns, &rows);
        assert_eq!(b.path_columns, vec!["p"]);
        assert!(b.json_columns.is_empty());
        let g = extract_age_graph(&columns, &rows);
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.paths.len(), 1);
        assert_eq!(
            g.node("node:844424930131969").unwrap().properties["age"],
            "NaN"
        );
    }

    #[test]
    fn a_returned_path_is_the_rows_only_path() {
        // `RETURN a, k, b, p` with `p = (a)-[k]->(b)`: the loose elements and
        // the path describe the same walk, so path view gets one per row.
        let path = format!("[{ANN}, {KNOWS}, {BOB}]::path");
        let columns = vec![col("a"), col("k"), col("b"), col("p")];
        let rows = vec![vec![s(ANN), s(KNOWS), s(BOB), s(&path)]];
        let g = extract_age_graph(&columns, &rows);
        assert_eq!(g.nodes.len(), 2);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.paths.len(), 1);
        assert_eq!(g.paths[0].edges, vec![g.edges[0].id.clone()]);
    }

    #[test]
    fn lone_edges_get_stub_endpoints() {
        let columns = vec![col("e")];
        let rows = vec![vec![s(KNOWS)]];
        let g = extract_age_graph(&columns, &rows);
        assert_eq!(g.edges.len(), 1);
        assert_eq!(g.nodes.len(), 2);
        assert!(
            g.nodes
                .iter()
                .all(|n| n.labels.is_empty() && n.rows == vec![0])
        );
    }

    #[test]
    fn scalar_results_are_not_graphs() {
        let columns = vec![col("name"), col("age")];
        let rows = vec![vec![s(r#""Ann""#), s("22")]];
        assert!(age_bindings(&columns, &rows).is_empty());
        assert!(extract_age_graph(&columns, &rows).is_empty());
    }

    #[test]
    fn expand_results_merge_onto_the_clicked_node() {
        use crate::graph::engines::pg_age::{AgeGraph, expand_request_for_node};
        use crate::graph::sqlgen::{ExpandDirection, GraphSqlGen};
        let columns = vec![col("n")];
        let mut shown = extract_age_graph(&columns, &[vec![s(ANN)]]);
        let ann = shown.node("node:844424930131969").unwrap().clone();
        let req = expand_request_for_node(&ann, ExpandDirection::Outgoing, &[], 25).unwrap();
        assert_eq!(req.vertex_table, "Person");
        let q = AgeGraph
            .expand_queries(&sqlly_lang::graph::PropertyGraph::new("social"), &req)
            .unwrap();
        assert!(q[0].sql.contains("id(s) = 844424930131969"));
        // The expand query returns s, e, n: Ann again, the edge, Bob.
        let expand_cols = vec![col("s"), col("e"), col("n")];
        let expanded = extract_age_graph(&expand_cols, &[vec![s(ANN), s(KNOWS), s(BOB)]]);
        shown.merge(expanded, 1);
        assert_eq!(shown.nodes.len(), 2);
        assert_eq!(shown.edges.len(), 1);
        assert_eq!(
            shown.neighbors("node:844424930131969"),
            vec!["node:844424930131970"]
        );
        assert!(
            expand_request_for_node(
                &GraphNode {
                    id: "Person:1".into(),
                    labels: vec![],
                    properties: Default::default(),
                    rows: vec![],
                },
                ExpandDirection::Both,
                &[],
                5
            )
            .is_none()
        );
    }
}
