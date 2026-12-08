//! Result-to-graph extraction (the contract features 10–14 build on).
//!
//! A result set becomes a [`GraphResult`] — deduplicated nodes and edges plus
//! one [`GraphPath`] per row that matched a path — through
//! [`ResultBindings`]: which columns hold which element's id, label and
//! properties. Bindings come from two places:
//! - generated queries ([`super::sqlgen::GeneratedQuery`]) carry exact ones;
//! - user queries get [`infer_bindings`] from column names (`a_name`,
//!   `a.name`, `a__name`), the parsed pattern's variables and labels, and
//!   whole-element JSON columns (Apache AGE `agtype` vertices/edges/paths,
//!   SQL Server `$node_id` JSON, FalkorDB nodes rendered as JSON).
//!
//! Node identity is `"{scope}:{key|key…}"`, where scope is the vertex table
//! alias when known (else the label, else the variable). Generated expand
//! queries use the same scheme, so expanded neighbours merge into the
//! existing view ([`GraphResult::merge`]). Every node/edge remembers the
//! result rows it came from, for grid ↔ graph linked selection (14).

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::pattern::{GraphPattern, VariableKind};
use sqlly_lang::graph::{PropertyGraph, name_eq};
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ElementKind {
    Node,
    Edge,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum LabelSource {
    None,
    Fixed(String),
    /// A column holding the label text.
    Column(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum IdSource {
    /// Key columns, by result column name.
    Columns(Vec<String>),
    /// Known key values (the vertex an expand started from).
    Constant(Vec<Value>),
    /// No key: edges get `source->target` + label; nodes get the row index.
    Synthesized,
}

/// How to read one pattern element out of each row.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementBinding {
    /// Pattern variable (or a generated name).
    pub variable: String,
    pub kind: ElementKind,
    /// Identity scope (vertex/edge table alias, else label, else variable).
    pub scope: String,
    pub id: IdSource,
    pub label: LabelSource,
    /// (property name, result column name).
    pub properties: Vec<(String, String)>,
    /// Edges: (source variable, destination variable), in edge direction.
    pub endpoints: Option<(String, String)>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ResultBindings {
    pub elements: Vec<ElementBinding>,
    /// Columns whose cells are whole elements as JSON (AGE `::vertex` /
    /// `::edge`, FalkorDB nodes, SQL Server `$node_id`).
    pub json_columns: Vec<String>,
    /// Columns whose cells are whole paths (AGE `::path`, JSON arrays of
    /// elements).
    pub path_columns: Vec<String>,
}

impl ResultBindings {
    pub fn is_empty(&self) -> bool {
        self.elements.is_empty() && self.json_columns.is_empty() && self.path_columns.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphNode {
    pub id: String,
    pub labels: Vec<String>,
    pub properties: Map<String, Value>,
    /// Result row indexes this node appeared in.
    pub rows: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphEdge {
    pub id: String,
    pub label: Option<String>,
    pub source: String,
    pub target: String,
    pub properties: Map<String, Value>,
    pub rows: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GraphPath {
    /// Node ids in path order (length = edges + 1 for a complete path).
    pub nodes: Vec<String>,
    pub edges: Vec<String>,
    pub row: usize,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphResult {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub paths: Vec<GraphPath>,
    #[serde(skip)]
    node_index: HashMap<String, usize>,
    #[serde(skip)]
    edge_index: HashMap<String, usize>,
}

impl GraphResult {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.edges.is_empty()
    }

    pub fn node(&self, id: &str) -> Option<&GraphNode> {
        self.node_index.get(id).and_then(|&i| self.nodes.get(i))
    }

    pub fn edge(&self, id: &str) -> Option<&GraphEdge> {
        self.edge_index.get(id).and_then(|&i| self.edges.get(i))
    }

    /// Insert or merge a node (labels/properties/rows union).
    pub fn upsert_node(&mut self, node: GraphNode) -> usize {
        if let Some(&i) = self.node_index.get(&node.id) {
            let existing = &mut self.nodes[i];
            for l in node.labels {
                if !existing.labels.iter().any(|x| name_eq(x, &l)) {
                    existing.labels.push(l);
                }
            }
            for (k, v) in node.properties {
                existing.properties.entry(k).or_insert(v);
            }
            for r in node.rows {
                if !existing.rows.contains(&r) {
                    existing.rows.push(r);
                }
            }
            i
        } else {
            let i = self.nodes.len();
            self.node_index.insert(node.id.clone(), i);
            self.nodes.push(node);
            i
        }
    }

    pub fn upsert_edge(&mut self, edge: GraphEdge) -> usize {
        if let Some(&i) = self.edge_index.get(&edge.id) {
            let existing = &mut self.edges[i];
            for (k, v) in edge.properties {
                existing.properties.entry(k).or_insert(v);
            }
            for r in edge.rows {
                if !existing.rows.contains(&r) {
                    existing.rows.push(r);
                }
            }
            i
        } else {
            let i = self.edges.len();
            self.edge_index.insert(edge.id.clone(), i);
            self.edges.push(edge);
            i
        }
    }

    /// Merge another result in (expand on double-click, feature 11). Row
    /// indexes of `other` are offset by `row_offset` so they stay distinct.
    pub fn merge(&mut self, other: GraphResult, row_offset: usize) {
        for mut n in other.nodes {
            n.rows.iter_mut().for_each(|r| *r += row_offset);
            self.upsert_node(n);
        }
        for mut e in other.edges {
            e.rows.iter_mut().for_each(|r| *r += row_offset);
            self.upsert_edge(e);
        }
        for mut p in other.paths {
            p.row += row_offset;
            self.paths.push(p);
        }
    }

    /// Ids of nodes adjacent to `id` (either direction).
    pub fn neighbors(&self, id: &str) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for e in &self.edges {
            let other = if e.source == id {
                &e.target
            } else if e.target == id {
                &e.source
            } else {
                continue;
            };
            if !out.contains(&other.as_str()) {
                out.push(other);
            }
        }
        out
    }

    /// (in-degree, out-degree) of `id` among the loaded edges.
    pub fn degree(&self, id: &str) -> (usize, usize) {
        let inn = self.edges.iter().filter(|e| e.target == id).count();
        let out = self.edges.iter().filter(|e| e.source == id).count();
        (inn, out)
    }

    /// Node and edge ids that came from result row `row` (grid → graph).
    pub fn elements_for_row(&self, row: usize) -> (Vec<&str>, Vec<&str>) {
        (
            self.nodes
                .iter()
                .filter(|n| n.rows.contains(&row))
                .map(|n| n.id.as_str())
                .collect(),
            self.edges
                .iter()
                .filter(|e| e.rows.contains(&row))
                .map(|e| e.id.as_str())
                .collect(),
        )
    }

    /// Rebuild lookup indexes (after deserializing).
    pub fn reindex(&mut self) {
        self.node_index = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
        self.edge_index = self
            .edges
            .iter()
            .enumerate()
            .map(|(i, e)| (e.id.clone(), i))
            .collect();
    }
}

/// Cell → JSON value. Text that is itself JSON stays text here; JSON
/// columns are parsed by [`parse_element_json`].
pub fn cell_to_value(cell: &CellValue) -> Value {
    match cell {
        CellValue::Null => Value::Null,
        CellValue::Bool(b) => Value::Bool(*b),
        CellValue::I64(n) => Value::from(*n),
        CellValue::F64(f) => serde_json::Number::from_f64(*f)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        CellValue::String(s) => Value::String(s.clone()),
        CellValue::Bytes(b) => Value::String(b.iter().map(|x| format!("{x:02x}")).collect()),
    }
}

/// Stable text for an id component.
fn key_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "∅".to_string(),
        other => other.to_string(),
    }
}

pub fn node_id(scope: &str, key: &[Value]) -> String {
    let parts: Vec<String> = key.iter().map(key_text).collect();
    format!("{scope}:{}", parts.join("|"))
}

/// Strip AGE `::vertex` / `::edge` / `::path` annotations outside strings.
fn strip_agtype_annotations(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let b = text.as_bytes();
    let mut i = 0;
    let mut in_str = false;
    while i < b.len() {
        let c = b[i];
        if in_str {
            if c == b'\\' && i + 1 < b.len() {
                out.push_str(&text[i..i + 2.min(b.len() - i)]);
                i += 2;
                continue;
            }
            if c == b'"' {
                in_str = false;
            }
        } else if c == b'"' {
            in_str = true;
        } else if c == b':' && b.get(i + 1) == Some(&b':') {
            let mut j = i + 2;
            while j < b.len() && (b[j].is_ascii_alphanumeric() || b[j] == b'_') {
                j += 1;
            }
            i = j;
            continue;
        }
        // Push whole UTF-8 sequences.
        let width = match c {
            0xC0..=0xDF => 2,
            0xE0..=0xEF => 3,
            0xF0..=0xF7 => 4,
            _ => 1,
        };
        let end = (i + width).min(b.len());
        out.push_str(text.get(i..end).unwrap_or(""));
        i = end;
    }
    out
}

/// A whole element read from a JSON-ish cell.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonElement {
    Node(GraphNode),
    Edge(GraphEdge),
    Path(Vec<JsonElement>),
}

fn obj_str(o: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    keys.iter()
        .find_map(|k| o.get(*k))
        .filter(|v| !v.is_null())
        .map(key_text)
}

fn element_from_object(o: &Map<String, Value>) -> Option<JsonElement> {
    // SQL Server $node_id / $edge_id JSON.
    if let (Some(Value::String(kind)), Some(table)) = (o.get("type"), o.get("table")) {
        let table = key_text(table);
        let schema = o.get("schema").map(key_text).unwrap_or_default();
        let id = format!(
            "{schema}.{table}:{}",
            o.get("id").map(key_text).unwrap_or_default()
        );
        return Some(if kind.eq_ignore_ascii_case("edge") {
            JsonElement::Edge(GraphEdge {
                id,
                label: Some(table),
                source: String::new(),
                target: String::new(),
                properties: Map::new(),
                rows: Vec::new(),
            })
        } else {
            JsonElement::Node(GraphNode {
                id,
                labels: vec![table],
                properties: Map::new(),
                rows: Vec::new(),
            })
        });
    }
    let id = obj_str(o, &["id", "@id", "element_id"])?;
    let properties = match o.get("properties") {
        Some(Value::Object(p)) => p.clone(),
        _ => Map::new(),
    };
    let source = obj_str(o, &["start_id", "src", "source", "startNode", "src_node"]);
    let target = obj_str(o, &["end_id", "dst", "target", "endNode", "dest_node"]);
    let label = obj_str(o, &["label", "type", "relationshipType"]);
    if let (Some(source), Some(target)) = (source, target) {
        return Some(JsonElement::Edge(GraphEdge {
            id: format!("edge:{id}"),
            label,
            source: format!("node:{source}"),
            target: format!("node:{target}"),
            properties,
            rows: Vec::new(),
        }));
    }
    let labels = match o.get("labels") {
        Some(Value::Array(a)) => a.iter().map(key_text).collect(),
        _ => label.into_iter().collect(),
    };
    Some(JsonElement::Node(GraphNode {
        id: format!("node:{id}"),
        labels,
        properties,
        rows: Vec::new(),
    }))
}

/// Parse a cell holding a whole vertex/edge/path. Accepts AGE agtype text
/// (`{…}::vertex`, `[…]::path`), plain JSON objects/arrays, and SQL Server
/// `$node_id` JSON. JSON element ids are scoped `node:`/`edge:` so they never
/// collide with relational ids.
pub fn parse_element_json(text: &str) -> Option<JsonElement> {
    let trimmed = text.trim();
    if !(trimmed.starts_with('{') || trimmed.starts_with('[')) {
        return None;
    }
    let cleaned = strip_agtype_annotations(trimmed);
    let value: Value = serde_json::from_str(&cleaned).ok()?;
    match value {
        Value::Object(o) => element_from_object(&o),
        Value::Array(items) => {
            let parts: Vec<JsonElement> = items
                .iter()
                .filter_map(|v| v.as_object().and_then(element_from_object))
                .collect();
            (!parts.is_empty()).then_some(JsonElement::Path(parts))
        }
        _ => None,
    }
}

fn column_index(columns: &[ResultColumn], name: &str) -> Option<usize> {
    columns
        .iter()
        .position(|c| c.name == name)
        .or_else(|| columns.iter().position(|c| name_eq(&c.name, name)))
}

/// Build a [`GraphResult`] from a result set and its bindings. Never fails:
/// bindings that name missing columns read as nulls, unparsable JSON cells
/// are skipped.
pub fn extract_graph(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    bindings: &ResultBindings,
) -> GraphResult {
    let mut out = GraphResult::default();
    let cell = |row: &[CellValue], name: &str| -> Value {
        column_index(columns, name)
            .and_then(|i| row.get(i))
            .map(cell_to_value)
            .unwrap_or(Value::Null)
    };
    let json_cols: Vec<usize> = bindings
        .json_columns
        .iter()
        .chain(&bindings.path_columns)
        .filter_map(|n| column_index(columns, n))
        .collect();

    for (r, row) in rows.iter().enumerate() {
        let mut ids: HashMap<&str, String> = HashMap::new();
        let mut path_nodes: Vec<String> = Vec::new();
        let mut path_edges: Vec<String> = Vec::new();
        // Nodes first so edges can reference them.
        for b in bindings
            .elements
            .iter()
            .filter(|b| b.kind == ElementKind::Node)
        {
            let key: Vec<Value> = match &b.id {
                IdSource::Columns(cols) => cols.iter().map(|c| cell(row, c)).collect(),
                IdSource::Constant(v) => v.clone(),
                IdSource::Synthesized => vec![Value::from(r as u64)],
            };
            if key.iter().all(Value::is_null) {
                continue; // OPTIONAL MATCH / outer join miss.
            }
            let label = match &b.label {
                LabelSource::None => None,
                LabelSource::Fixed(l) => Some(l.clone()),
                LabelSource::Column(c) => match cell(row, c) {
                    Value::Null => None,
                    v => Some(key_text(&v)),
                },
            };
            let mut properties = Map::new();
            for (p, c) in &b.properties {
                properties.insert(p.clone(), cell(row, c));
            }
            let id = node_id(&b.scope, &key);
            out.upsert_node(GraphNode {
                id: id.clone(),
                labels: label.into_iter().collect(),
                properties,
                rows: vec![r],
            });
            path_nodes.push(id.clone());
            ids.insert(b.variable.as_str(), id);
        }
        for b in bindings
            .elements
            .iter()
            .filter(|b| b.kind == ElementKind::Edge)
        {
            let Some((s, t)) = &b.endpoints else {
                continue;
            };
            let (Some(source), Some(target)) = (ids.get(s.as_str()), ids.get(t.as_str())) else {
                continue;
            };
            let label = match &b.label {
                LabelSource::None => None,
                LabelSource::Fixed(l) => Some(l.clone()),
                LabelSource::Column(c) => match cell(row, c) {
                    Value::Null => None,
                    v => Some(key_text(&v)),
                },
            };
            let id = match &b.id {
                IdSource::Columns(cols) => node_id(
                    &b.scope,
                    &cols.iter().map(|c| cell(row, c)).collect::<Vec<_>>(),
                ),
                IdSource::Constant(v) => node_id(&b.scope, v),
                IdSource::Synthesized => format!(
                    "{}:{source}->{target}",
                    label.as_deref().unwrap_or(&b.scope)
                ),
            };
            let mut properties = Map::new();
            for (p, c) in &b.properties {
                properties.insert(p.clone(), cell(row, c));
            }
            out.upsert_edge(GraphEdge {
                id: id.clone(),
                label,
                source: source.clone(),
                target: target.clone(),
                properties,
                rows: vec![r],
            });
            path_edges.push(id);
        }
        // Whole-element JSON columns.
        let mut explicit_path = false;
        for &ci in &json_cols {
            let Some(CellValue::String(text)) = row.get(ci) else {
                continue;
            };
            let Some(el) = parse_element_json(text) else {
                continue;
            };
            let mut flat = Vec::new();
            match el {
                JsonElement::Path(parts) => flat.extend(parts),
                other => flat.push(other),
            }
            let is_path = flat.len() > 1;
            let mut pn = Vec::new();
            let mut pe = Vec::new();
            for el in flat {
                match el {
                    JsonElement::Node(mut n) => {
                        n.rows = vec![r];
                        pn.push(n.id.clone());
                        out.upsert_node(n);
                    }
                    JsonElement::Edge(mut e) => {
                        e.rows = vec![r];
                        pe.push(e.id.clone());
                        if !e.source.is_empty() && !e.target.is_empty() {
                            out.upsert_edge(e);
                        }
                    }
                    JsonElement::Path(_) => {}
                }
            }
            if is_path {
                explicit_path = true;
                out.paths.push(GraphPath {
                    nodes: pn,
                    edges: pe,
                    row: r,
                });
            } else {
                path_nodes.extend(pn);
                path_edges.extend(pe);
            }
        }
        // A row that returned its path (`RETURN a, k, b, p`) already has it;
        // the loose elements would only repeat it.
        if !explicit_path && !path_edges.is_empty() && path_nodes.len() > 1 {
            out.paths.push(GraphPath {
                nodes: path_nodes,
                edges: path_edges,
                row: r,
            });
        }
    }
    out
}

/// Split `a.name`, `a__name` or `a_name` into (variable, property) when the
/// variable is one of `vars`. Longest variable wins (`ab_c` with vars `a`,
/// `ab`).
fn split_column<'a>(column: &'a str, vars: &[&str]) -> Option<(usize, &'a str)> {
    let mut best: Option<(usize, &str, usize)> = None;
    for (i, v) in vars.iter().enumerate() {
        for sep in [".", "__", "_"] {
            let prefix_len = v.len() + sep.len();
            if column.len() > prefix_len
                && column.is_char_boundary(v.len())
                && column[..v.len()].eq_ignore_ascii_case(v)
                && column[v.len()..].starts_with(sep)
            {
                let rest = &column[prefix_len..];
                if best.is_none_or(|(_, _, l)| v.len() > l) {
                    best = Some((i, rest, v.len()));
                }
            }
        }
    }
    best.map(|(i, rest, _)| (i, rest))
}

/// Guess bindings for a user query's result.
///
/// - With a parsed pattern: columns named after a variable (`a`, holding
///   JSON) become JSON columns; `a.prop` / `a__prop` / `a_prop` become
///   properties; a property named `id` or one of the vertex table's key
///   columns becomes the id. Labels come from the pattern when it names a
///   single label, scope from the graph model when that label maps to one
///   vertex table. Edges get endpoints from the pattern's hops.
/// - Without one: JSON-looking columns, `*_path`/`path` columns, and a
///   `source`/`target`-style pair as an edge list.
pub fn infer_bindings(
    columns: &[ResultColumn],
    sample_row: Option<&[CellValue]>,
    pattern: Option<&GraphPattern>,
    graph: Option<&PropertyGraph>,
) -> ResultBindings {
    let mut b = ResultBindings::default();
    let sample_json = |i: usize| match sample_row.and_then(|r| r.get(i)) {
        Some(CellValue::String(s)) => parse_element_json(s),
        _ => None,
    };
    let looks_json = |i: usize| sample_json(i).is_some();
    let Some(pattern) = pattern else {
        for (i, c) in columns.iter().enumerate() {
            if let Some(el) = sample_json(i) {
                if matches!(el, JsonElement::Path(_))
                    || c.name.to_ascii_lowercase().contains("path")
                {
                    b.path_columns.push(c.name.clone());
                } else {
                    b.json_columns.push(c.name.clone());
                }
            }
        }
        infer_edge_list(columns, &mut b);
        return b;
    };

    let decls = pattern.variables();
    let vars: Vec<&str> = decls.iter().map(|d| d.name.as_str()).collect();
    let mut props: Vec<Vec<(String, String)>> = vec![Vec::new(); decls.len()];
    for (i, c) in columns.iter().enumerate() {
        if let Some(d) = decls.iter().find(|d| name_eq(&d.name, &c.name))
            && (looks_json(i) || d.kind == VariableKind::Path)
        {
            if d.kind == VariableKind::Path {
                b.path_columns.push(c.name.clone());
            } else {
                b.json_columns.push(c.name.clone());
            }
            continue;
        }
        if let Some((vi, prop)) = split_column(&c.name, &vars) {
            props[vi].push((prop.to_string(), c.name.clone()));
        }
    }
    let mut var_scope: Vec<String> = Vec::new();
    for (d, props) in decls.iter().zip(props) {
        let kind = match d.kind {
            VariableKind::Vertex => ElementKind::Node,
            VariableKind::Edge => ElementKind::Edge,
            VariableKind::Path => {
                var_scope.push(d.name.clone());
                continue;
            }
        };
        let single_label = (d.labels.len() == 1).then(|| d.labels[0].clone());
        let table_key: Option<(String, Vec<String>)> = match (&single_label, graph, kind) {
            (Some(l), Some(g), ElementKind::Node) => match g.vertex_tables_with_label(l)[..] {
                [v] => Some((v.alias.clone(), v.key.clone())),
                _ => None,
            },
            (Some(l), Some(g), ElementKind::Edge) => match g.edge_tables_with_label(l)[..] {
                [e] => Some((e.alias.clone(), e.key.clone())),
                _ => None,
            },
            _ => None,
        };
        let scope = table_key
            .as_ref()
            .map(|(a, _)| a.clone())
            .or_else(|| single_label.clone())
            .unwrap_or_else(|| d.name.clone());
        var_scope.push(scope.clone());
        let key_names: Vec<String> = table_key.map(|(_, k)| k).unwrap_or_default();
        let id_cols: Vec<String> = if !key_names.is_empty()
            && key_names
                .iter()
                .all(|k| props.iter().any(|(p, _)| name_eq(p, k)))
        {
            key_names
                .iter()
                .filter_map(|k| {
                    props
                        .iter()
                        .find(|(p, _)| name_eq(p, k))
                        .map(|(_, c)| c.clone())
                })
                .collect()
        } else {
            props
                .iter()
                .filter(|(p, _)| p.eq_ignore_ascii_case("id"))
                .map(|(_, c)| c.clone())
                .collect()
        };
        if props.is_empty() {
            continue;
        }
        let id = if id_cols.is_empty() {
            match kind {
                // Without a key, identify a node by all its properties.
                ElementKind::Node => {
                    IdSource::Columns(props.iter().map(|(_, c)| c.clone()).collect())
                }
                ElementKind::Edge => IdSource::Synthesized,
            }
        } else {
            IdSource::Columns(id_cols)
        };
        b.elements.push(ElementBinding {
            variable: d.name.clone(),
            kind,
            scope,
            id,
            label: single_label.map_or(LabelSource::None, LabelSource::Fixed),
            properties: props,
            endpoints: None,
        });
    }
    // Endpoints from hops.
    for hop in pattern.hops() {
        let Some(ev) = hop.edge.filler.variable.as_ref() else {
            continue;
        };
        let (s, t) = hop.oriented();
        let sv = s
            .and_then(|v| v.filler.variable.as_ref())
            .map(|v| v.name.clone());
        let tv = t
            .and_then(|v| v.filler.variable.as_ref())
            .map(|v| v.name.clone());
        if let (Some(sv), Some(tv)) = (sv, tv)
            && let Some(eb) = b
                .elements
                .iter_mut()
                .find(|e| e.kind == ElementKind::Edge && name_eq(&e.variable, &ev.name))
        {
            eb.endpoints = Some((sv, tv));
        }
    }
    // Edges the user did not project: synthesize them between projected
    // vertices so a two-vertex projection still draws an edge.
    for (i, hop) in pattern.hops().into_iter().enumerate() {
        let (s, t) = hop.oriented();
        let sv = s
            .and_then(|v| v.filler.variable.as_ref())
            .map(|v| v.name.clone());
        let tv = t
            .and_then(|v| v.filler.variable.as_ref())
            .map(|v| v.name.clone());
        let (Some(sv), Some(tv)) = (sv, tv) else {
            continue;
        };
        let has_nodes = [&sv, &tv].iter().all(|v| {
            b.elements
                .iter()
                .any(|e| e.kind == ElementKind::Node && name_eq(&e.variable, v))
        });
        let already = b.elements.iter().any(|e| {
            e.kind == ElementKind::Edge
                && e.endpoints
                    .as_ref()
                    .is_some_and(|(a, c)| name_eq(a, &sv) && name_eq(c, &tv))
        });
        if has_nodes && !already {
            let label = hop
                .edge
                .filler
                .label_expr()
                .and_then(|l| l.single())
                .map(str::to_string);
            b.elements.push(ElementBinding {
                variable: hop
                    .edge
                    .filler
                    .variable
                    .as_ref()
                    .map_or_else(|| format!("_e{i}"), |v| v.name.clone()),
                kind: ElementKind::Edge,
                scope: label.clone().unwrap_or_else(|| format!("_e{i}")),
                id: IdSource::Synthesized,
                label: label.map_or(LabelSource::None, LabelSource::Fixed),
                properties: Vec::new(),
                endpoints: Some((sv, tv)),
            });
        }
    }
    b
}

/// `source`/`target`-style column pairs (recursive-CTE fallback output).
fn infer_edge_list(columns: &[ResultColumn], b: &mut ResultBindings) {
    const SRC: &[&str] = &["source", "src", "from_id", "from", "parent_id", "start_id"];
    const DST: &[&str] = &["target", "dst", "to_id", "to", "child_id", "end_id"];
    let find = |names: &[&str]| {
        names
            .iter()
            .find_map(|n| columns.iter().find(|c| name_eq(&c.name, n)))
    };
    let (Some(s), Some(t)) = (find(SRC), find(DST)) else {
        return;
    };
    for (var, col) in [("_src", s), ("_dst", t)] {
        b.elements.push(ElementBinding {
            variable: var.to_string(),
            kind: ElementKind::Node,
            scope: "node".to_string(),
            id: IdSource::Columns(vec![col.name.clone()]),
            label: LabelSource::None,
            properties: Vec::new(),
            endpoints: None,
        });
    }
    let label = columns
        .iter()
        .find(|c| {
            ["label", "type", "relationship"]
                .iter()
                .any(|n| name_eq(&c.name, n))
        })
        .map_or(LabelSource::None, |c| LabelSource::Column(c.name.clone()));
    b.elements.push(ElementBinding {
        variable: "_edge".to_string(),
        kind: ElementKind::Edge,
        scope: "edge".to_string(),
        id: IdSource::Synthesized,
        label,
        properties: Vec::new(),
        endpoints: Some(("_src".to_string(), "_dst".to_string())),
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_lang::graph::model::sample_social_graph;
    use sqlly_lang::graph::pattern::parse_pgq_pattern;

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

    #[test]
    fn pattern_columns_become_nodes_edges_and_paths() {
        let pattern = parse_pgq_pattern("(a IS Person)-[k IS Knows]->(b IS Person)").pattern;
        let g = sample_social_graph();
        let columns = cols(&["a_id", "a_name", "k_since", "b_id", "b_name"]);
        let rows = vec![
            vec![
                CellValue::I64(1),
                s("Ann"),
                CellValue::I64(2019),
                CellValue::I64(2),
                s("Bob"),
            ],
            vec![
                CellValue::I64(1),
                s("Ann"),
                CellValue::I64(2020),
                CellValue::I64(3),
                s("Cy"),
            ],
        ];
        let b = infer_bindings(
            &columns,
            rows.first().map(|r| r.as_slice()),
            Some(&pattern),
            Some(&g),
        );
        let r = extract_graph(&columns, &rows, &b);
        assert_eq!(r.nodes.len(), 3, "{:?}", r.nodes);
        assert_eq!(r.edges.len(), 2);
        let ann = r.node("person:1").expect("scoped by vertex table alias");
        assert_eq!(ann.rows, vec![0, 1]);
        assert_eq!(ann.labels, vec!["Person"]);
        assert_eq!(ann.properties["name"], Value::from("Ann"));
        assert_eq!(r.degree("person:1"), (0, 2));
        assert_eq!(r.neighbors("person:1"), vec!["person:2", "person:3"]);
        assert_eq!(r.paths.len(), 2);
        assert_eq!(r.paths[1].nodes, vec!["person:1", "person:3"]);
        let (nodes, edges) = r.elements_for_row(1);
        assert_eq!(nodes.len(), 2);
        assert_eq!(edges.len(), 1);
    }

    #[test]
    fn left_edges_point_the_right_way() {
        let pattern = parse_pgq_pattern("(c IS Company)<-[w IS WorksAt]-(p IS Person)").pattern;
        let columns = cols(&["c.id", "p.id"]);
        let rows = vec![vec![CellValue::I64(9), CellValue::I64(1)]];
        let b = infer_bindings(&columns, None, Some(&pattern), Some(&sample_social_graph()));
        let r = extract_graph(&columns, &rows, &b);
        assert_eq!(r.edges.len(), 1, "unprojected edge is synthesized");
        assert_eq!(r.edges[0].source, "person:1");
        assert_eq!(r.edges[0].target, "company:9");
    }

    #[test]
    fn age_agtype_columns() {
        let columns = cols(&["p"]);
        let path = r#"[{"id": 1, "label": "Person", "properties": {"name": "Ann"}}::vertex, {"id": 7, "label": "KNOWS", "end_id": 2, "start_id": 1, "properties": {}}::edge, {"id": 2, "label": "Person", "properties": {"name": "Bob::x"}}::vertex]::path"#;
        let rows = vec![vec![s(path)]];
        let b = infer_bindings(&columns, Some(&rows[0]), None, None);
        assert_eq!(b.path_columns, vec!["p"]);
        let r = extract_graph(&columns, &rows, &b);
        assert_eq!(r.nodes.len(), 2);
        assert_eq!(r.edges.len(), 1);
        assert_eq!(r.edges[0].source, "node:1");
        assert_eq!(r.paths.len(), 1);
        assert_eq!(
            r.node("node:2").unwrap().properties["name"],
            Value::from("Bob::x"),
            "annotations inside strings are kept"
        );
    }

    #[test]
    fn sqlserver_node_id_json() {
        let el = parse_element_json(r#"{"type":"node","schema":"dbo","table":"Person","id":3}"#);
        match el {
            Some(JsonElement::Node(n)) => {
                assert_eq!(n.id, "dbo.Person:3");
                assert_eq!(n.labels, vec!["Person"]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn edge_list_without_pattern() {
        let columns = cols(&["source", "target", "label"]);
        let rows = vec![
            vec![CellValue::I64(1), CellValue::I64(2), s("parent")],
            vec![CellValue::I64(2), CellValue::I64(3), s("parent")],
        ];
        let b = infer_bindings(&columns, Some(&rows[0]), None, None);
        let r = extract_graph(&columns, &rows, &b);
        assert_eq!(r.nodes.len(), 3);
        assert_eq!(r.edges.len(), 2);
        assert_eq!(r.edges[0].label.as_deref(), Some("parent"));
    }

    #[test]
    fn merge_dedupes_and_offsets_rows() {
        let mut a = GraphResult::default();
        a.upsert_node(GraphNode {
            id: "person:1".into(),
            labels: vec!["Person".into()],
            properties: Map::new(),
            rows: vec![0],
        });
        let mut b = GraphResult::default();
        b.upsert_node(GraphNode {
            id: "person:1".into(),
            labels: vec![],
            properties: Map::new(),
            rows: vec![0],
        });
        b.upsert_node(GraphNode {
            id: "person:2".into(),
            labels: vec![],
            properties: Map::new(),
            rows: vec![1],
        });
        a.merge(b, 10);
        assert_eq!(a.nodes.len(), 2);
        assert_eq!(a.node("person:1").unwrap().rows, vec![0, 10]);
        assert_eq!(a.node("person:2").unwrap().rows, vec![11]);
    }

    #[test]
    fn garbage_cells_are_ignored() {
        for t in [
            "{",
            "[1,2]",
            "{\"x\":1}",
            "{}::vertex",
            "\"str\"",
            "",
            "[{]",
        ] {
            let _ = parse_element_json(t);
        }
        let columns = cols(&["a"]);
        let rows = vec![vec![s("{not json")], vec![CellValue::Null], vec![]];
        let b = ResultBindings {
            json_columns: vec!["a".into(), "missing".into()],
            ..ResultBindings::default()
        };
        assert!(extract_graph(&columns, &rows, &b).is_empty());
    }
}
