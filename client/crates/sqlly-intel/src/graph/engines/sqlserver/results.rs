//! SQL Server MATCH results → [`GraphResult`] (features 10 and 12, and the
//! node identity feature 11's expand merges onto).
//!
//! The generic [`crate::graph::infer_bindings`] reads column *names*, which
//! is not enough here: `SELECT p1.name, p2.name` returns two columns called
//! `name`, and labels never appear in the result. This reads the query text
//! instead: the select list says which FROM alias each column belongs to,
//! the FROM list says which table (and so which node or edge table) each
//! alias is, and the MATCH says how they connect.
//!
//! Node identity follows the shared scheme `"{vertex alias}:{key}"`:
//! - the table's primary key when the query selects all of it (the same id
//!   [`super::SqlServerGraph`]'s expand queries produce, so double-click
//!   expands merge onto the node);
//! - else `#<graph id>` from a selected `$node_id` (what expand uses for a
//!   table without a primary key);
//! - else the selected values (`~name=Alice`), else one node per row.
//!
//! `SHORTEST_PATH` rows become [`GraphPath`]s: the anchor node plus one node
//! per element of the `STRING_AGG(x.col, sep) WITHIN GROUP (GRAPH PATH)`
//! aggregates (the primary key aggregate gives ids, the others properties),
//! edges between consecutive nodes carrying the edge aggregates. A
//! `LAST_NODE(x)` chain continues from the path's last node.

use super::resolve::{GraphTableKind, table_kind};
use super::statement::{QueryBlock, SelectExpr, query_blocks};
use crate::graph::result::{GraphEdge, GraphNode, GraphPath, GraphResult, cell_to_value, node_id};
use serde_json::{Map, Value};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::pattern::{PathElement, PathSearch, VertexPattern};
use sqlly_lang::graph::{PropertyGraph, VertexTable, name_eq};

/// The graph id from a `$node_id` / `$edge_id` JSON cell, as `#<id>`.
pub fn graph_id_key(cell: &CellValue) -> Option<String> {
    let CellValue::String(text) = cell else {
        return None;
    };
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let id = v.get("id")?;
    if v.get("type").is_none() || v.get("table").is_none() {
        return None;
    }
    Some(format!(
        "#{}",
        match id {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        }
    ))
}

/// Where each select item landed in the result.
fn column_positions(block: &QueryBlock, columns: &[ResultColumn]) -> Option<Vec<Option<usize>>> {
    let has_star = block
        .select
        .iter()
        .any(|s| matches!(s.expr, SelectExpr::Star { .. }));
    if !has_star && block.select.len() == columns.len() {
        return Some((0..columns.len()).map(Some).collect());
    }
    // Name-based: only unambiguous names.
    let out: Vec<Option<usize>> = block
        .select
        .iter()
        .map(|s| {
            let name = s.column_name()?;
            let hits: Vec<usize> = columns
                .iter()
                .enumerate()
                .filter(|(_, c)| {
                    name_eq(&c.name, &name)
                        || (name.starts_with('$')
                            && c.name
                                .to_ascii_lowercase()
                                .starts_with(&name.to_ascii_lowercase()))
                })
                .map(|(i, _)| i)
                .collect();
            (hits.len() == 1).then(|| hits[0])
        })
        .collect();
    out.iter().any(Option::is_some).then_some(out)
}

struct Ctx<'a> {
    block: &'a QueryBlock,
    graph: &'a PropertyGraph,
    pos: Vec<Option<usize>>,
}

impl Ctx<'_> {
    /// (column name, value) for every plain `alias.column` select item.
    fn columns_of(&self, alias: &str, row: &[CellValue]) -> Vec<(String, CellValue)> {
        self.block
            .select
            .iter()
            .zip(&self.pos)
            .filter_map(|(s, p)| match (&s.expr, p) {
                (
                    SelectExpr::Column {
                        qualifier: Some(q),
                        column,
                    },
                    Some(i),
                ) if q.eq_ignore_ascii_case(alias) => Some((column.clone(), row.get(*i)?.clone())),
                _ => None,
            })
            .collect()
    }

    fn vertex(&self, alias: &str) -> Option<&VertexTable> {
        match table_kind(self.graph, &self.block.item(alias)?.table) {
            GraphTableKind::Node(v) => Some(v),
            _ => None,
        }
    }

    fn edge_scope(&self, alias: &str) -> Option<(String, String)> {
        match table_kind(self.graph, &self.block.item(alias)?.table) {
            GraphTableKind::Edge(e) => Some((
                e.alias.clone(),
                e.labels
                    .first()
                    .map_or(e.table.name.clone(), |l| l.name.clone()),
            )),
            _ => None,
        }
    }

    fn is_for_path(&self, alias: &str) -> bool {
        self.block.item(alias).is_some_and(|i| i.for_path.is_some())
    }

    /// Build (or find) the node for `alias` in `row`.
    fn node(
        &self,
        alias: &str,
        row: &[CellValue],
        r: usize,
        out: &mut GraphResult,
    ) -> Option<String> {
        let v = self.vertex(alias)?;
        let cols = self.columns_of(alias, row);
        let get = |name: &str| cols.iter().find(|(c, _)| name_eq(c, name)).map(|(_, v)| v);
        let key: Vec<Value> = if !v.key.is_empty() && v.key.iter().all(|k| get(k).is_some()) {
            let vals: Vec<Value> = v
                .key
                .iter()
                .map(|k| cell_to_value(get(k).expect("checked")))
                .collect();
            if vals.iter().all(Value::is_null) {
                return None;
            }
            vals
        } else if let Some(gid) = cols
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case("$node_id"))
            .and_then(|(_, cell)| graph_id_key(cell))
        {
            vec![Value::String(gid)]
        } else if cols.iter().any(|(c, _)| !c.starts_with('$')) {
            let text: Vec<String> = cols
                .iter()
                .filter(|(c, _)| !c.starts_with('$'))
                .map(|(c, v)| format!("{c}={}", text_of(v)))
                .collect();
            vec![Value::String(format!("~{}", text.join(",")))]
        } else {
            vec![Value::String(format!("row{r}:{alias}"))]
        };
        let mut properties = Map::new();
        for (c, cell) in &cols {
            if !c.starts_with('$') {
                properties.insert(c.clone(), cell_to_value(cell));
            }
        }
        let id = node_id(&v.alias, &key);
        out.upsert_node(GraphNode {
            id: id.clone(),
            labels: v
                .labels
                .first()
                .map(|l| l.name.clone())
                .into_iter()
                .collect(),
            properties,
            rows: vec![r],
        });
        Some(id)
    }

    fn edge(
        &self,
        alias: &str,
        src: &str,
        dst: &str,
        row: &[CellValue],
        r: usize,
        out: &mut GraphResult,
    ) -> Option<String> {
        let (scope, label) = self.edge_scope(alias)?;
        let cols = self.columns_of(alias, row);
        let id = match cols
            .iter()
            .find(|(c, _)| c.eq_ignore_ascii_case("$edge_id"))
            .and_then(|(_, cell)| graph_id_key(cell))
        {
            Some(gid) => node_id(&scope, &[Value::String(gid)]),
            None => format!("{scope}:{src}->{dst}"),
        };
        let mut properties = Map::new();
        for (c, cell) in &cols {
            if !c.starts_with('$') {
                properties.insert(c.clone(), cell_to_value(cell));
            }
        }
        out.upsert_edge(GraphEdge {
            id: id.clone(),
            label: Some(label),
            source: src.to_string(),
            target: dst.to_string(),
            properties,
            rows: vec![r],
        });
        Some(id)
    }
}

fn text_of(c: &CellValue) -> String {
    match cell_to_value(c) {
        Value::String(s) => s,
        Value::Null => "∅".into(),
        v => v.to_string(),
    }
}

fn var(v: &VertexPattern) -> Option<&str> {
    v.filler.variable.as_ref().map(|i| i.name.as_str())
}

/// Build the graph for a SQL Server MATCH query's result. `None` when the
/// text has no MATCH or its select list can't be lined up with `columns`
/// (the caller then falls back to name-based inference).
pub fn extract_sqlserver_graph(
    sql: &str,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    graph: &PropertyGraph,
) -> Option<GraphResult> {
    let blocks = query_blocks(sql);
    let block = blocks
        .iter()
        .filter(|b| !b.matches.is_empty())
        .min_by_key(|b| (b.depth, b.span.start))?;
    let pos = column_positions(block, columns)?;
    let ctx = Ctx { block, graph, pos };
    let mut out = GraphResult::default();
    for (r, row) in rows.iter().enumerate() {
        // Shortest paths first, so LAST_NODE chains can continue them.
        let mut last_node: Vec<(String, String)> = Vec::new();
        for m in &block.matches {
            for p in &m.parse.pattern.paths {
                if p.search == Some(PathSearch::AnyShortest)
                    && let Some((alias, path)) = shortest_path(&ctx, &p.elements, row, r, &mut out)
                {
                    if let Some(last) = path.nodes.last() {
                        last_node.push((alias, last.clone()));
                    }
                    out.paths.push(path);
                }
            }
        }
        for m in &block.matches {
            for p in &m.parse.pattern.paths {
                if p.search.is_some() {
                    continue;
                }
                let mut path = GraphPath {
                    nodes: Vec::new(),
                    edges: Vec::new(),
                    row: r,
                };
                let resolve = |alias: &str, out: &mut GraphResult| -> Option<String> {
                    if ctx.is_for_path(alias) {
                        return last_node
                            .iter()
                            .find(|(a, _)| a.eq_ignore_ascii_case(alias))
                            .map(|(_, id)| id.clone());
                    }
                    ctx.node(alias, row, r, out)
                };
                let mut prev: Option<String> = None;
                let mut pending_edge: Option<(String, bool)> = None;
                for e in &p.elements {
                    match e {
                        PathElement::Vertex(v) => {
                            let Some(alias) = var(v) else { break };
                            let Some(id) = resolve(alias, &mut out) else {
                                break;
                            };
                            if let (Some(pid), Some((ealias, left))) = (&prev, pending_edge.take())
                            {
                                let (s, t) = if left {
                                    (id.as_str(), pid.as_str())
                                } else {
                                    (pid.as_str(), id.as_str())
                                };
                                if let Some(eid) = ctx.edge(&ealias, s, t, row, r, &mut out) {
                                    path.edges.push(eid);
                                }
                            }
                            path.nodes.push(id.clone());
                            prev = Some(id);
                        }
                        PathElement::Edge(ed) => {
                            pending_edge = ed.filler.variable.as_ref().map(|v| {
                                (
                                    v.name.clone(),
                                    ed.direction == sqlly_lang::graph::pattern::EdgeDirection::Left,
                                )
                            });
                        }
                        PathElement::Group(_) => break,
                    }
                }
                if !path.edges.is_empty() {
                    out.paths.push(path);
                }
            }
        }
    }
    Some(out)
}

/// One SHORTEST_PATH row → nodes, edges and a path. Returns the recursive
/// node alias (for LAST_NODE) and the path.
fn shortest_path(
    ctx: &Ctx<'_>,
    elements: &[PathElement],
    row: &[CellValue],
    r: usize,
    out: &mut GraphResult,
) -> Option<(String, GraphPath)> {
    // Left-anchored `a(-(e)->b)+` or right-anchored `(a<-(e)-)+b`.
    let (anchor, group, anchor_first) = match elements {
        [PathElement::Vertex(a), PathElement::Group(g)] => (a, g, true),
        [PathElement::Group(g), PathElement::Vertex(a)] => (a, g, false),
        _ => return None,
    };
    let inner = group.alternatives.first()?;
    let (edge_alias, node_alias, left) =
        inner
            .iter()
            .fold((None, None, false), |(e, n, l), el| match el {
                PathElement::Edge(ed) => (
                    ed.filler.variable.as_ref().map(|v| v.name.clone()),
                    n,
                    ed.direction == sqlly_lang::graph::pattern::EdgeDirection::Left,
                ),
                PathElement::Vertex(v) => (e, var(v).map(str::to_string), l),
                PathElement::Group(_) => (e, n, l),
            });
    let (edge_alias, node_alias) = (edge_alias?, node_alias?);
    let anchor_id = ctx.node(var(anchor)?, row, r, out)?;
    let v = ctx.vertex(&node_alias)?;
    let (edge_scope, edge_label) = ctx.edge_scope(&edge_alias)?;
    // Aggregates per alias: (column, function, values).
    let mut node_aggs: Vec<(String, Vec<String>)> = Vec::new();
    let mut edge_aggs: Vec<(String, Vec<String>)> = Vec::new();
    let mut last_values: Vec<(String, CellValue)> = Vec::new();
    let mut hops: Option<i64> = None;
    for (s, p) in ctx.block.select.iter().zip(&ctx.pos) {
        let (
            SelectExpr::PathAgg {
                function,
                qualifier,
                column,
                separator,
            },
            Some(i),
        ) = (&s.expr, p)
        else {
            continue;
        };
        let Some(cell) = row.get(*i) else { continue };
        match function.as_str() {
            "string_agg" => {
                let sep = separator.clone().unwrap_or_else(|| ",".into());
                let text = text_of(cell);
                let parts: Vec<String> = if matches!(cell, CellValue::Null) || text.is_empty() {
                    Vec::new()
                } else {
                    text.split(sep.as_str()).map(str::to_string).collect()
                };
                if qualifier.eq_ignore_ascii_case(&node_alias) {
                    node_aggs.push((column.clone(), parts));
                } else if qualifier.eq_ignore_ascii_case(&edge_alias) {
                    edge_aggs.push((column.clone(), parts));
                }
            }
            "last_value" if qualifier.eq_ignore_ascii_case(&node_alias) => {
                last_values.push((column.clone(), cell.clone()))
            }
            "count" => {
                if let CellValue::I64(n) = cell {
                    hops = Some(*n);
                }
            }
            _ => {}
        }
    }
    let mut path = GraphPath {
        nodes: vec![anchor_id.clone()],
        edges: Vec::new(),
        row: r,
    };
    let label = v.labels.first().map(|l| l.name.clone());
    let node_ids: Vec<(String, Map<String, Value>)> = if let Some(len) = node_aggs
        .iter()
        .map(|(_, p)| p.len())
        .max()
        .filter(|n| *n > 0)
    {
        // Key aggregate (single-column primary key) gives ids.
        let key_agg = (v.key.len() == 1)
            .then(|| node_aggs.iter().find(|(c, _)| name_eq(c, &v.key[0])))
            .flatten();
        (0..len)
            .map(|i| {
                let mut props = Map::new();
                for (c, parts) in &node_aggs {
                    if let Some(x) = parts.get(i) {
                        props.insert(c.clone(), typed(x));
                    }
                }
                let id = match key_agg.and_then(|(_, parts)| parts.get(i)) {
                    Some(k) => node_id(&v.alias, &[typed(k)]),
                    None => {
                        let (c, parts) = &node_aggs[0];
                        node_id(
                            &v.alias,
                            &[Value::String(format!(
                                "~{c}={}",
                                parts.get(i).map_or("∅", String::as_str)
                            ))],
                        )
                    }
                };
                (id, props)
            })
            .collect()
    } else if !last_values.is_empty() {
        // Only the end of the path is known.
        let mut props = Map::new();
        for (c, cell) in &last_values {
            props.insert(c.clone(), cell_to_value(cell));
        }
        let key = (v.key.len() == 1)
            .then(|| last_values.iter().find(|(c, _)| name_eq(c, &v.key[0])))
            .flatten();
        let id = match key {
            Some((_, cell)) => node_id(&v.alias, &[cell_to_value(cell)]),
            None => node_id(
                &v.alias,
                &[Value::String(format!(
                    "~{}",
                    last_values
                        .iter()
                        .map(|(c, x)| format!("{c}={}", text_of(x)))
                        .collect::<Vec<_>>()
                        .join(",")
                ))],
            ),
        };
        let n = node_ids_single(out, &id, &label, props, r);
        let mut eprops = Map::new();
        if let Some(h) = hops {
            eprops.insert("hops".into(), Value::from(h));
        }
        let (s, t) = if anchor_first ^ left {
            (anchor_id.clone(), n.clone())
        } else {
            (n.clone(), anchor_id.clone())
        };
        let eid = format!("{edge_scope}*:{s}->{t}");
        out.upsert_edge(GraphEdge {
            id: eid.clone(),
            label: Some(format!("{edge_label}*")),
            source: s,
            target: t,
            properties: eprops,
            rows: vec![r],
        });
        path.nodes.push(n);
        path.edges.push(eid);
        return Some((node_alias, path));
    } else {
        return None;
    };
    let mut prev = anchor_id;
    for (i, (id, props)) in node_ids.into_iter().enumerate() {
        node_ids_single(out, &id, &label, props, r);
        let mut eprops = Map::new();
        for (c, parts) in &edge_aggs {
            if let Some(x) = parts.get(i) {
                eprops.insert(c.clone(), typed(x));
            }
        }
        let (s, t) = if anchor_first ^ left {
            (prev.clone(), id.clone())
        } else {
            (id.clone(), prev.clone())
        };
        let eid = format!("{edge_scope}:{s}->{t}");
        out.upsert_edge(GraphEdge {
            id: eid.clone(),
            label: Some(edge_label.clone()),
            source: s,
            target: t,
            properties: eprops,
            rows: vec![r],
        });
        path.edges.push(eid);
        path.nodes.push(id.clone());
        prev = id;
    }
    Some((node_alias, path))
}

fn node_ids_single(
    out: &mut GraphResult,
    id: &str,
    label: &Option<String>,
    properties: Map<String, Value>,
    r: usize,
) -> String {
    out.upsert_node(GraphNode {
        id: id.to_string(),
        labels: label.iter().cloned().collect(),
        properties,
        rows: vec![r],
    });
    id.to_string()
}

/// Aggregated text back to a JSON value: integers stay numbers so ids match
/// the ones built from typed key columns.
fn typed(s: &str) -> Value {
    s.parse::<i64>()
        .map(Value::from)
        .unwrap_or_else(|_| Value::String(s.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::engines::sqlserver::SqlServerGraph;
    use crate::graph::engines::sqlserver::fixture::{cols, demo_graph, s};
    use crate::graph::sqlgen::{ExpandDirection, ExpandRequest, GraphSqlGen};

    fn i(n: i64) -> CellValue {
        CellValue::I64(n)
    }

    #[test]
    fn duplicate_column_names_still_land_on_the_right_alias() {
        let sql = "SELECT p1.id, p1.name, f.since, p2.id, p2.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p2)";
        let columns = cols(&["id", "name", "since", "id", "name"]);
        let rows = vec![
            vec![i(1), s("Alice"), i(2015), i(2), s("Bob")],
            vec![i(1), s("Alice"), i(2018), i(3), s("Carol")],
            vec![i(2), s("Bob"), i(2020), i(4), s("Dan")],
        ];
        let g = extract_sqlserver_graph(sql, &columns, &rows, &demo_graph()).unwrap();
        assert_eq!(g.nodes.len(), 4);
        let bob = g.node("Person:2").unwrap();
        assert_eq!(bob.properties["name"], Value::from("Bob"));
        assert_eq!(bob.rows, vec![0, 2]);
        assert_eq!(bob.labels, vec!["Person"]);
        assert_eq!(g.edges.len(), 3);
        let e = &g.edges[0];
        assert_eq!(
            (e.source.as_str(), e.target.as_str()),
            ("Person:1", "Person:2")
        );
        assert_eq!(e.properties["since"], Value::from(2015));
        assert_eq!(e.label.as_deref(), Some("friendOf"));
        assert_eq!(g.paths.len(), 3);
        assert_eq!(g.elements_for_row(1).0, vec!["Person:1", "Person:3"]);
    }

    #[test]
    fn node_ids_match_expand_so_double_click_merges() {
        let sql = "SELECT p.id, p.name, c.id, c.name FROM Person p, livesIn l, City c WHERE MATCH(p-(l)->c)";
        let mut view = extract_sqlserver_graph(
            sql,
            &cols(&["id", "name", "id", "name"]),
            &[vec![i(1), s("Alice"), i(1), s("Seattle")]],
            &demo_graph(),
        )
        .unwrap();
        // Expand Seattle (incoming): the core expand's result for Bob.
        let q = SqlServerGraph
            .expand_queries(
                &demo_graph(),
                &ExpandRequest {
                    vertex_table: "City".into(),
                    key: vec![Value::from(1)],
                    direction: ExpandDirection::Incoming,
                    edge_labels: vec![],
                    limit: 10,
                },
            )
            .unwrap();
        let livesin = q.iter().find(|q| q.sql.contains("livesIn")).unwrap();
        let ecols = cols(&["e__edge_id", "n__id", "n__name", "n__age"]);
        let erows = vec![vec![s("#1"), i(2), s("Bob"), i(29)]];
        let expanded = crate::graph::extract_graph(&ecols, &erows, &livesin.bindings);
        view.merge(expanded, 1);
        assert!(view.node("City:1").is_some());
        assert_eq!(
            view.nodes.len(),
            3,
            "{:?}",
            view.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()
        );
        assert_eq!(view.degree("City:1"), (2, 0));
    }

    #[test]
    fn node_id_json_and_edge_id_json() {
        let sql = "SELECT a.$node_id, a.name, f.$edge_id, b.$node_id, b.name FROM Person a, friendOf f, Person b WHERE MATCH(a-(f)->b)";
        let n = |id: i64| {
            s(&format!(
                r#"{{"type":"node","schema":"dbo","table":"Person","id":{id}}}"#
            ))
        };
        let e = |id: i64| {
            s(&format!(
                r#"{{"type":"edge","schema":"dbo","table":"friendOf","id":{id}}}"#
            ))
        };
        let rows = vec![vec![n(0), s("Alice"), e(0), n(1), s("Bob")]];
        let columns = cols(&[
            "$node_id_E1C6",
            "name",
            "$edge_id_3D24",
            "$node_id_E1C6",
            "name",
        ]);
        // Person has a primary key but the query didn't select it.
        let g = extract_sqlserver_graph(sql, &columns, &rows, &demo_graph()).unwrap();
        assert!(g.node("Person:#0").is_some());
        assert!(g.edge("friendOf:#0").is_some());
    }

    #[test]
    fn shortest_path_rows_become_paths() {
        // Real rows from SQL Server 2022 on the demo database.
        let sql = "SELECT p1.id, p1.name, STRING_AGG(p2.id, '->') WITHIN GROUP (GRAPH PATH) AS ids, STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) AS names, STRING_AGG(f.since, '->') WITHIN GROUP (GRAPH PATH) AS years, COUNT(p2.id) WITHIN GROUP (GRAPH PATH) AS hops FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+)) AND p1.id = 1";
        let columns = cols(&["id", "name", "ids", "names", "years", "hops"]);
        let rows = vec![
            vec![i(1), s("Alice"), s("2"), s("Bob"), s("2015"), i(1)],
            vec![
                i(1),
                s("Alice"),
                s("2->7->8"),
                s("Bob->Grace->Heidi"),
                s("2015->2022->2016"),
                i(3),
            ],
        ];
        let g = extract_sqlserver_graph(sql, &columns, &rows, &demo_graph()).unwrap();
        assert_eq!(g.paths.len(), 2);
        let p = &g.paths[1];
        assert_eq!(
            p.nodes,
            vec!["Person:1", "Person:2", "Person:7", "Person:8"]
        );
        assert_eq!(p.edges.len(), 3);
        let grace = g.node("Person:7").unwrap();
        assert_eq!(grace.properties["name"], Value::from("Grace"));
        let hop = g.edge(&p.edges[1]).unwrap();
        assert_eq!(hop.properties["since"], Value::from(2022));
        assert_eq!(
            (hop.source.as_str(), hop.target.as_str()),
            ("Person:2", "Person:7")
        );
        // Bob from row 0 and row 1 is one node.
        assert_eq!(g.node("Person:2").unwrap().rows, vec![0, 1]);
    }

    #[test]
    fn shortest_path_with_last_node_chain_and_names_only() {
        let sql = "SELECT p1.name, STRING_AGG(p2.name, '->') WITHIN GROUP (GRAPH PATH) AS friends, c.name FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2, livesIn l, City c WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2){1,2}) AND LAST_NODE(p2)-(l)->c)";
        let columns = cols(&["name", "friends", "name"]);
        let rows = vec![vec![s("Alice"), s("Bob->Dan"), s("Berlin")]];
        let g = extract_sqlserver_graph(sql, &columns, &rows, &demo_graph()).unwrap();
        let dan = "Person:~name=Dan";
        assert!(
            g.node(dan).is_some(),
            "{:?}",
            g.nodes.iter().map(|n| &n.id).collect::<Vec<_>>()
        );
        let lives = g
            .edges
            .iter()
            .find(|e| e.label.as_deref() == Some("livesIn"))
            .unwrap();
        assert_eq!(lives.source, dan);
        assert_eq!(lives.target, "City:~name=Berlin");
        assert_eq!(g.paths.len(), 2);
    }

    #[test]
    fn last_value_only_gives_a_starred_edge() {
        let sql = "SELECT p1.id, LAST_VALUE(p2.id) WITHIN GROUP (GRAPH PATH) AS last_id, COUNT(p2.id) WITHIN GROUP (GRAPH PATH) AS hops FROM Person p1, friendOf FOR PATH f, Person FOR PATH p2 WHERE MATCH(SHORTEST_PATH(p1(-(f)->p2)+))";
        let g = extract_sqlserver_graph(
            sql,
            &cols(&["id", "last_id", "hops"]),
            &[vec![i(1), i(9), i(2)]],
            &demo_graph(),
        )
        .unwrap();
        let e = &g.edges[0];
        assert_eq!(e.label.as_deref(), Some("friendOf*"));
        assert_eq!(e.properties["hops"], Value::from(2));
        assert_eq!(
            (e.source.as_str(), e.target.as_str()),
            ("Person:1", "Person:9")
        );
    }

    #[test]
    fn non_match_queries_are_left_to_inference() {
        assert!(
            extract_sqlserver_graph("SELECT 1 AS x", &cols(&["x"]), &[], &demo_graph()).is_none()
        );
    }
}
