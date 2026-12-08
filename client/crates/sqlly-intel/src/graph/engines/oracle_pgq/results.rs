//! Oracle `GRAPH_TABLE` results as graphs (feature 10 on Oracle).
//!
//! Oracle's `VERTEX_ID(v)` / `EDGE_ID(e)` return JSON naming the element
//! table and its key (in the table's column order, not the graph KEY order):
//! `{"GRAPH_OWNER":"GRAPH","GRAPH_NAME":"SOCIAL","ELEM_TABLE":"PERSONS","KEY_VALUE":{"ID":1}}`.
//! [`with_element_ids`] appends one such column per pattern variable to the
//! `COLUMNS` list (serialized to `VARCHAR2`, so every driver reads it as
//! text), and [`extract_graph`] turns the rows into a [`GraphResult`] whose
//! node ids are `"{ELEM_TABLE}:{key|key}"`: the same ids the expand queries
//! produce (element name = vertex table alias), so a double-click expand
//! merges onto the nodes already drawn. Nodes come out right even when a
//! label spans several element tables or the key is not a projected
//! property.

use crate::graph::result::{GraphEdge, GraphNode, GraphResult, cell_to_value, node_id};
use serde_json::{Map, Value};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::PropertyGraph;
use sqlly_lang::graph::locate::find_graph_table_calls;
use sqlly_lang::graph::name_eq;
use sqlly_lang::graph::pattern::{GraphPattern, PathElement, VariableKind};

/// Suffix of the id columns [`with_element_ids`] adds (`a__ORAID`).
pub const ID_SUFFIX: &str = "__ORAID";

/// A parsed `VERTEX_ID` / `EDGE_ID` value.
#[derive(Debug, Clone, PartialEq)]
pub struct OracleElementId {
    pub owner: String,
    pub graph: String,
    /// The element table name (the vertex/edge table alias in the graph).
    pub element: String,
    /// Key columns and values, in the order Oracle reports them.
    pub key: Vec<(String, Value)>,
}

impl OracleElementId {
    /// `"{element}:{key|key}"` with the key in `KEY_VALUE` order.
    pub fn node_id(&self) -> String {
        let values: Vec<Value> = self.key.iter().map(|(_, v)| v.clone()).collect();
        node_id(&self.element, &values)
    }

    /// Like [`Self::node_id`], but with the key in the graph's `KEY` order,
    /// the order the expand queries use. `KEY_VALUE` follows the table's
    /// column order instead (`KEY (ya, zb)` on a `(zb, ya)` table reports
    /// `{"ZB":…,"YA":…}`), so composite keys need the model to line up.
    pub fn node_id_in(&self, graph: Option<&PropertyGraph>, kind: VariableKind) -> String {
        let key = graph.and_then(|g| match kind {
            VariableKind::Edge => g.edge(&self.element).map(|e| &e.key),
            _ => g.vertex(&self.element).map(|v| &v.key),
        });
        if let Some(key) = key
            && key.len() == self.key.len()
        {
            let ordered: Option<Vec<Value>> = key
                .iter()
                .map(|k| {
                    self.key
                        .iter()
                        .find(|(n, _)| name_eq(n, k))
                        .map(|(_, v)| v.clone())
                })
                .collect();
            if let Some(values) = ordered {
                return node_id(&self.element, &values);
            }
        }
        self.node_id()
    }
}

pub fn parse_element_id(text: &str) -> Option<OracleElementId> {
    let trimmed = text.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let value: Value = serde_json::from_str(trimmed).ok()?;
    let o = value.as_object()?;
    let s = |k: &str| o.get(k).and_then(Value::as_str).map(str::to_string);
    let key = match o.get("KEY_VALUE")? {
        Value::Object(m) => m.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
        _ => return None,
    };
    Some(OracleElementId {
        owner: s("GRAPH_OWNER").unwrap_or_default(),
        graph: s("GRAPH_NAME").unwrap_or_default(),
        element: s("ELEM_TABLE")?,
        key,
    })
}

/// Variables whose element ids `GRAPH_TABLE` can project: vertex and edge
/// variables outside any quantifier (a quantified variable is a group
/// variable, which `VERTEX_ID` rejects).
pub fn singleton_variables(pattern: &GraphPattern) -> Vec<(String, VariableKind)> {
    fn walk(list: &[PathElement], quantified: bool, out: &mut Vec<(String, VariableKind)>) {
        for e in list {
            match e {
                PathElement::Vertex(v) if !quantified => {
                    if let Some(var) = &v.filler.variable {
                        push(out, &var.name, VariableKind::Vertex);
                    }
                }
                PathElement::Edge(ed) if !quantified && ed.quantifier.is_none() => {
                    if let Some(var) = &ed.filler.variable {
                        push(out, &var.name, VariableKind::Edge);
                    }
                }
                PathElement::Group(g) => {
                    let q = quantified || g.quantifier.is_some();
                    for alt in &g.alternatives {
                        walk(alt, q, out);
                    }
                }
                _ => {}
            }
        }
    }
    fn push(out: &mut Vec<(String, VariableKind)>, name: &str, kind: VariableKind) {
        if !out.iter().any(|(n, _)| name_eq(n, name)) {
            out.push((name.to_string(), kind));
        }
    }
    let mut out = Vec::new();
    for p in &pattern.paths {
        walk(&p.elements, false, &mut out);
    }
    out
}

fn id_column(var: &str) -> String {
    format!("{var}{ID_SUFFIX}")
}

/// `sql` with an element id column added to every `GRAPH_TABLE … COLUMNS
/// (…)` for each singleton variable that does not have one yet. `None` when
/// nothing was added.
pub fn with_element_ids(sql: &str) -> Option<String> {
    let mut edits: Vec<(usize, String)> = Vec::new();
    for call in find_graph_table_calls(sql) {
        let Some(cols) = call.columns_span else {
            continue;
        };
        let existing = cols.slice(sql).to_ascii_uppercase();
        let mut add = Vec::new();
        for (var, kind) in singleton_variables(&call.pattern.pattern) {
            let col = id_column(&var);
            if existing.contains(&col.to_ascii_uppercase()) {
                continue;
            }
            let func = match kind {
                VariableKind::Edge => "EDGE_ID",
                _ => "VERTEX_ID",
            };
            add.push(format!(
                "JSON_SERIALIZE({func}({var}) RETURNING VARCHAR2(4000)) AS \"{}\"",
                col.replace('"', "\"\"")
            ));
        }
        if add.is_empty() {
            continue;
        }
        let body = cols.slice(sql);
        let sep = if body.trim().is_empty() { "" } else { ", " };
        // Insert after the last non-space byte of the COLUMNS body.
        let insert_at = cols.start + body.trim_end().len();
        edits.push((insert_at, format!("{sep}{}", add.join(", "))));
    }
    if edits.is_empty() {
        return None;
    }
    let mut out = sql.to_string();
    edits.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    for (at, text) in edits {
        out.insert_str(at, &text);
    }
    Some(out)
}

/// `a_x`, `a__x`, `a.x` → (variable index, property). Longest variable wins.
fn split_column<'a>(column: &'a str, vars: &[(String, VariableKind)]) -> Option<(usize, &'a str)> {
    let mut best: Option<(usize, &str, usize)> = None;
    for (i, (v, _)) in vars.iter().enumerate() {
        for sep in ["__", ".", "_"] {
            let n = v.len() + sep.len();
            if column.len() > n
                && column.is_char_boundary(v.len())
                && column[..v.len()].eq_ignore_ascii_case(v)
                && column[v.len()..].starts_with(sep)
                && best.is_none_or(|(_, _, l)| v.len() > l)
            {
                best = Some((i, &column[n..], v.len()));
            }
        }
    }
    best.map(|(i, p, _)| (i, p))
}

fn labels_of(graph: Option<&PropertyGraph>, element: &str, kind: VariableKind) -> Vec<String> {
    let Some(g) = graph else {
        return Vec::new();
    };
    match kind {
        VariableKind::Edge => g.edge(element).map(|e| &e.labels),
        _ => g.vertex(element).map(|v| &v.labels),
    }
    .map(|ls| ls.iter().map(|l| l.name.clone()).collect())
    .unwrap_or_default()
}

/// Build the graph from a result of a query rewritten by
/// [`with_element_ids`]. Properties come from `<var>_<prop>`,
/// `<var>__<prop>` and `<var>.<prop>` columns; labels from the graph model
/// when given, else the pattern's label, else the element table name.
pub fn extract_graph(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    pattern: &GraphPattern,
    graph: Option<&PropertyGraph>,
) -> GraphResult {
    let vars = singleton_variables(pattern);
    let decls = pattern.variables();
    let id_cols: Vec<Option<usize>> = vars
        .iter()
        .map(|(v, _)| {
            let want = id_column(v);
            columns.iter().position(|c| name_eq(&c.name, &want))
        })
        .collect();
    let mut prop_cols: Vec<Vec<(String, usize)>> = vec![Vec::new(); vars.len()];
    for (ci, c) in columns.iter().enumerate() {
        if id_cols.contains(&Some(ci)) {
            continue;
        }
        if let Some((vi, prop)) = split_column(&c.name, &vars) {
            prop_cols[vi].push((prop.to_string(), ci));
        }
    }
    let hops = pattern.hops();
    let mut out = GraphResult::default();
    for (r, row) in rows.iter().enumerate() {
        let mut ids: Vec<Option<(String, OracleElementId)>> = vec![None; vars.len()];
        for (vi, (var, kind)) in vars.iter().enumerate() {
            let Some(ci) = id_cols[vi] else { continue };
            let Some(CellValue::String(text)) = row.get(ci) else {
                continue;
            };
            let Some(eid) = parse_element_id(text) else {
                continue;
            };
            ids[vi] = Some((eid.node_id_in(graph, *kind), eid.clone()));
            if *kind != VariableKind::Vertex {
                continue;
            }
            let mut labels = labels_of(graph, &eid.element, *kind);
            if labels.is_empty() {
                labels = decls
                    .iter()
                    .find(|d| name_eq(&d.name, var))
                    .filter(|d| d.labels.len() == 1)
                    .map(|d| d.labels.clone())
                    .unwrap_or_else(|| vec![eid.element.clone()]);
            }
            let mut properties = Map::new();
            for (p, ci) in &prop_cols[vi] {
                properties.insert(p.clone(), row.get(*ci).map_or(Value::Null, cell_to_value));
            }
            out.upsert_node(GraphNode {
                id: eid.node_id_in(graph, *kind),
                labels,
                properties,
                rows: vec![r],
            });
        }
        for hop in &hops {
            let Some(ev) = hop.edge.filler.variable.as_ref() else {
                continue;
            };
            let (s, t) = hop.oriented();
            let var_id = |name: &str| {
                vars.iter()
                    .position(|(v, _)| name_eq(v, name))
                    .and_then(|i| ids[i].as_ref())
            };
            let (Some(s), Some(t)) = (
                s.and_then(|v| v.filler.variable.as_ref()),
                t.and_then(|v| v.filler.variable.as_ref()),
            ) else {
                continue;
            };
            let (Some((sid, _)), Some((tid, _)), Some((eid_text, eid))) =
                (var_id(&s.name), var_id(&t.name), var_id(&ev.name))
            else {
                continue;
            };
            let vi = vars
                .iter()
                .position(|(v, _)| name_eq(v, &ev.name))
                .unwrap_or(0);
            let mut properties = Map::new();
            for (p, ci) in &prop_cols[vi] {
                properties.insert(p.clone(), row.get(*ci).map_or(Value::Null, cell_to_value));
            }
            let label = labels_of(graph, &eid.element, VariableKind::Edge)
                .into_iter()
                .next()
                .or_else(|| {
                    decls
                        .iter()
                        .find(|d| name_eq(&d.name, &ev.name))
                        .and_then(|d| d.labels.first().cloned())
                })
                .or_else(|| Some(eid.element.clone()));
            out.upsert_edge(GraphEdge {
                id: eid_text.clone(),
                label,
                source: sid.clone(),
                target: tid.clone(),
                properties,
                rows: vec![r],
            });
        }
    }
    out
}
