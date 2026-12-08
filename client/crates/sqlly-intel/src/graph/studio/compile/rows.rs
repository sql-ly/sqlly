//! Rows → [`GraphDelta`], and the path accumulator format.
//!
//! # Path accumulator format
//!
//! Recursive-CTE paths, SQL Server `STRING_AGG … WITHIN GROUP (GRAPH PATH)`
//! and SQL/PGQ `LISTAGG` paths all emit one text column of node elements
//! and one of edge elements, built by the SQL itself:
//!
//! ```text
//! path   := element (";" element)*
//! node   := type "=" comp ("|" comp)*
//! edge   := (">" | "<") type "=" comp ("|" comp)*      ">" = stored direction
//! comp   := tag ":" text                                tag ∈ i s d o u t b x
//! ```
//!
//! `type` and every `text` are percent-escaped: `%`, `;`, `|` always, and
//! `=`, `<`, `>` inside the type (the compiler escapes the type in Rust; the
//! SQL escapes values with nested `REPLACE`). Tags mirror
//! [`KeyValue::from_json`] so a path node gets the same identity as the
//! same row loaded by a search or expand: `i` is an integer column (or an
//! integral Oracle `NUMBER`), `s` text, `x` an engine id.
//!
//! Cypher engines return lists instead (`[x IN nodes(p) | id(x)]`), read by
//! the list branch of [`apply_mapping`].

use super::{EdgeColumns, NodeColumns, RowMapping};
use crate::graph::studio::identity::{EdgeIdentity, KeyValue, NodeIdentity, SourceScope};
use crate::graph::studio::scene::{DeltaEdge, DeltaNode, DeltaPath, GraphDelta};
use crate::graph::studio::schema::TypeId;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};

/// One element of a path accumulator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathElement {
    pub type_id: Option<String>,
    /// Edge elements only: traversed against the stored direction.
    pub reversed: bool,
    pub is_edge: bool,
    pub key: Vec<KeyValue>,
}

/// Percent-escape for path accumulator text.
pub fn path_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '%' => out.push_str("%25"),
            ';' => out.push_str("%3B"),
            '|' => out.push_str("%7C"),
            '=' => out.push_str("%3D"),
            '<' => out.push_str("%3C"),
            '>' => out.push_str("%3E"),
            c => out.push(c),
        }
    }
    out
}

fn path_unescape(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(b) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn comp_from_text(tag: &str, text: String) -> KeyValue {
    match tag {
        "i" => match text.parse::<i64>() {
            Ok(i) => KeyValue::Int(i),
            Err(_) => KeyValue::Decimal(text),
        },
        "d" => KeyValue::Decimal(text),
        "o" => KeyValue::Bool(matches!(text.as_str(), "1" | "true" | "TRUE" | "t")),
        "u" => KeyValue::Uuid(text),
        "t" => KeyValue::Temporal(text),
        "b" => KeyValue::Bytes(text),
        "x" => KeyValue::Opaque(text),
        _ => KeyValue::Text(text),
    }
}

/// Parse a path accumulator (see the module docs). Malformed elements are
/// skipped rather than guessed.
pub fn split_path_elements(text: &str) -> Vec<PathElement> {
    let mut out = Vec::new();
    for raw in text.split(';') {
        if raw.is_empty() {
            continue;
        }
        let (is_edge, reversed, body) = match raw.as_bytes()[0] {
            b'>' => (true, false, &raw[1..]),
            b'<' => (true, true, &raw[1..]),
            _ => (false, false, raw),
        };
        let (type_id, comps) = match body.split_once('=') {
            Some((t, rest)) => (Some(path_unescape(t)), rest),
            None => (None, body),
        };
        let key = comps
            .split('|')
            .filter(|c| !c.is_empty())
            .filter_map(|c| {
                let (tag, text) = c.split_once(':')?;
                Some(comp_from_text(tag, path_unescape(text)))
            })
            .collect();
        out.push(PathElement {
            type_id,
            reversed,
            is_edge,
            key,
        });
    }
    out
}

fn column_index(columns: &[String], name: &str) -> Option<usize> {
    columns
        .iter()
        .position(|c| c == name)
        .or_else(|| columns.iter().position(|c| c.eq_ignore_ascii_case(name)))
}

/// Apache AGE `agtype` text → JSON (`"Alice"`, `1`, `1.5::numeric`,
/// `{…}::vertex`). Plain text that is not JSON stays text.
fn decode_json_cell(v: &Value) -> Value {
    let Value::String(s) = v else {
        return v.clone();
    };
    let t = s.trim();
    if let Ok(parsed) = serde_json::from_str::<Value>(t) {
        return parsed;
    }
    for suffix in ["::numeric", "::vertex", "::edge", "::path"] {
        if let Some(stripped) = t.strip_suffix(suffix)
            && let Ok(parsed) = serde_json::from_str::<Value>(stripped)
        {
            return parsed;
        }
    }
    v.clone()
}

fn cell_text(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

struct Row<'a> {
    columns: &'a [String],
    cells: Vec<Value>,
}

impl Row<'_> {
    fn get(&self, name: &str) -> &Value {
        static NULL: Value = Value::Null;
        column_index(self.columns, name)
            .and_then(|i| self.cells.get(i))
            .unwrap_or(&NULL)
    }

    fn key(&self, cols: &[String], opaque: bool) -> Option<Vec<KeyValue>> {
        if cols.is_empty() {
            return None;
        }
        cols.iter()
            .map(|c| {
                let v = self.get(c);
                if v.is_null() {
                    None
                } else if opaque {
                    cell_text(v).map(KeyValue::Opaque)
                } else {
                    KeyValue::from_json(v)
                }
            })
            .collect()
    }

    fn type_of(&self, fixed: &Option<TypeId>, column: &Option<String>) -> Option<TypeId> {
        fixed.clone().or_else(|| {
            column
                .as_ref()
                .and_then(|c| cell_text(self.get(c)).map(TypeId))
        })
    }

    fn node(&self, scope: &SourceScope, n: &NodeColumns) -> Option<DeltaNode> {
        let type_id = self.type_of(&n.type_id, &n.type_column)?;
        let key = self.key(&n.key_columns, n.opaque_key)?;
        let id = NodeIdentity::new(scope.clone(), type_id.0.clone(), key);
        let mut properties = Map::new();
        for (name, col) in &n.properties {
            let v = self.get(col);
            if name == "*" {
                if let Value::Object(o) = v {
                    properties.extend(o.clone());
                }
            } else {
                properties.insert(name.clone(), v.clone());
            }
        }
        let caption = n
            .caption_column
            .as_ref()
            .and_then(|c| cell_text(self.get(c)))
            .unwrap_or_else(|| key_caption(&id));
        Some(DeltaNode {
            id,
            type_id,
            caption,
            properties,
        })
    }
}

fn key_caption(id: &NodeIdentity) -> String {
    id.key
        .iter()
        .map(KeyValue::display)
        .collect::<Vec<_>>()
        .join(", ")
}

#[derive(Default)]
struct Builder {
    delta: GraphDelta,
    node_index: HashMap<String, usize>,
    edge_seen: HashSet<String>,
    unresolved_seen: HashSet<String>,
}

impl Builder {
    fn add_node(&mut self, n: DeltaNode) {
        let key = n.id.canonical();
        match self.node_index.get(&key) {
            Some(&i) => {
                let existing = &mut self.delta.nodes[i];
                for (k, v) in n.properties {
                    if !v.is_null() || !existing.properties.contains_key(&k) {
                        existing.properties.insert(k, v);
                    }
                }
            }
            None => {
                self.node_index.insert(key, self.delta.nodes.len());
                self.delta.nodes.push(n);
            }
        }
    }

    fn add_bare_node(&mut self, id: &NodeIdentity) {
        if !self.node_index.contains_key(&id.canonical()) {
            self.add_node(DeltaNode {
                id: id.clone(),
                type_id: TypeId(id.type_id.clone()),
                caption: key_caption(id),
                properties: Map::new(),
            });
        }
    }

    fn add_edge(&mut self, e: DeltaEdge) {
        if self.edge_seen.insert(e.id.canonical()) {
            self.delta.edges.push(e);
        }
    }

    fn unresolved(&mut self, text: String) {
        if self.unresolved_seen.insert(text.clone()) {
            self.delta.unresolved_endpoints.push(text);
        }
    }
}

fn edge_identity(
    scope: &SourceScope,
    virtual_: bool,
    type_id: &TypeId,
    key: Vec<KeyValue>,
    source: NodeIdentity,
    target: NodeIdentity,
) -> EdgeIdentity {
    if virtual_ {
        EdgeIdentity::Virtual {
            type_id: type_id.0.clone(),
            source,
            target,
            row: key,
        }
    } else {
        EdgeIdentity::Native {
            scope: scope.clone(),
            type_id: type_id.0.clone(),
            key,
            source,
            target,
        }
    }
}

/// See [`super::apply_mapping`].
pub fn apply_mapping(
    mapping: &RowMapping,
    scope: &SourceScope,
    columns: &[String],
    rows: &[Vec<Value>],
) -> GraphDelta {
    let mut b = Builder::default();
    let mut per_group: HashMap<String, u32> = HashMap::new();
    let partition = mapping
        .limit_partition
        .as_ref()
        .and_then(|a| mapping.nodes.iter().find(|n| &n.alias == a));
    for raw in rows {
        let cells = if mapping.json_cells {
            raw.iter().map(decode_json_cell).collect()
        } else {
            raw.clone()
        };
        let row = Row { columns, cells };
        if let Some(limit) = mapping.row_limit {
            let group = partition
                .map(|p| {
                    p.key_columns
                        .iter()
                        .map(|c| row.get(c).to_string())
                        .collect::<Vec<_>>()
                        .join("\u{1f}")
                })
                .unwrap_or_default();
            let seen = per_group.entry(group).or_insert(0);
            *seen += 1;
            if *seen > limit {
                b.delta.truncated = true;
                continue;
            }
        }
        apply_row(mapping, scope, &row, &mut b);
    }
    b.delta
}

fn apply_row(mapping: &RowMapping, scope: &SourceScope, row: &Row<'_>, b: &mut Builder) {
    let mut resolved: HashMap<&str, NodeIdentity> = HashMap::new();
    for n in &mapping.nodes {
        if let Some(node) = row.node(scope, n) {
            resolved.insert(n.alias.as_str(), node.id.clone());
            b.add_node(node);
        }
    }
    // Edges sharing an alias are alternatives (one per candidate endpoint
    // table); the first whose two endpoints resolved is the edge.
    let mut aliases: Vec<&str> = Vec::new();
    for e in &mapping.edges {
        if !aliases.contains(&e.alias.as_str()) {
            aliases.push(&e.alias);
        }
    }
    for alias in aliases {
        let candidates: Vec<&EdgeColumns> =
            mapping.edges.iter().filter(|e| e.alias == alias).collect();
        apply_edge(scope, row, &candidates, &resolved, b);
    }
    if let Some((type_col, count_col)) = &mapping.count_columns
        && let Some(t) = cell_text(row.get(type_col))
    {
        let n = match row.get(count_col) {
            Value::Number(n) => n.as_u64().unwrap_or(0),
            Value::String(s) => s.trim().parse().unwrap_or(0),
            _ => 0,
        };
        let t = TypeId(t);
        match b.delta.counts.iter_mut().find(|(k, _)| *k == t) {
            Some((_, c)) => *c += n,
            None => b.delta.counts.push((t, n)),
        }
    }
    if let Some(col) = &mapping.path_node_keys_column {
        apply_path(mapping, scope, row, col, b);
    }
}

fn apply_edge(
    scope: &SourceScope,
    row: &Row<'_>,
    candidates: &[&EdgeColumns],
    resolved: &HashMap<&str, NodeIdentity>,
    b: &mut Builder,
) {
    let Some(first) = candidates.first() else {
        return;
    };
    let key = row.key(&first.key_columns, first.opaque_key);
    let any_endpoint = candidates.iter().any(|c| {
        resolved.contains_key(c.source_alias.as_str())
            || resolved.contains_key(c.target_alias.as_str())
    });
    let present = if first.key_columns.is_empty() {
        any_endpoint
    } else {
        key.is_some()
    };
    if !present {
        return;
    }
    for c in candidates {
        let (Some(s), Some(t)) = (
            resolved.get(c.source_alias.as_str()),
            resolved.get(c.target_alias.as_str()),
        ) else {
            continue;
        };
        let Some(type_id) = row.type_of(&c.type_id, &c.type_column) else {
            continue;
        };
        let mut properties = Map::new();
        for (name, col) in &c.properties {
            let v = row.get(col);
            if name == "*" {
                if let Value::Object(o) = v {
                    properties.extend(o.clone());
                }
            } else {
                properties.insert(name.clone(), v.clone());
            }
        }
        let id = edge_identity(
            scope,
            c.is_virtual,
            &type_id,
            key.clone().unwrap_or_default(),
            s.clone(),
            t.clone(),
        );
        b.add_edge(DeltaEdge {
            id,
            type_id,
            properties,
        });
        return;
    }
    // Present, but an endpoint is in no loaded table: report, never draw.
    let type_text = first
        .type_id
        .as_ref()
        .map(|t| t.0.clone())
        .or_else(|| {
            first
                .type_column
                .as_ref()
                .and_then(|c| cell_text(row.get(c)))
        })
        .unwrap_or_default();
    let known = candidates
        .iter()
        .flat_map(|c| [c.source_alias.as_str(), c.target_alias.as_str()])
        .find_map(|a| resolved.get(a))
        .map(NodeIdentity::display)
        .unwrap_or_default();
    let key_text = key
        .map(|k| {
            k.iter()
                .map(KeyValue::display)
                .collect::<Vec<_>>()
                .join(", ")
        })
        .map(|k| format!(" #{k}"))
        .unwrap_or_default();
    let refs: Vec<String> = first
        .properties
        .iter()
        .filter_map(|(name, col)| cell_text(row.get(col)).map(|v| format!("{name} = {v}")))
        .collect();
    let refs = if refs.is_empty() {
        String::new()
    } else {
        format!(" ({})", refs.join(", "))
    };
    b.unresolved(format!(
        "{type_text}{key_text}: {known} → endpoint not found{refs}"
    ));
}

fn json_list(v: &Value) -> Option<Vec<Value>> {
    match v {
        Value::Array(a) => Some(a.clone()),
        Value::String(s) if s.trim_start().starts_with('[') => {
            match serde_json::from_str::<Value>(s.trim()) {
                Ok(Value::Array(a)) => Some(a),
                // FalkorDB's text replies print string lists unquoted.
                _ => Some(
                    s.trim()
                        .trim_start_matches('[')
                        .trim_end_matches(']')
                        .split(',')
                        .map(|p| Value::String(p.trim().to_string()))
                        .filter(|p| p.as_str() != Some(""))
                        .collect(),
                ),
            }
        }
        _ => None,
    }
}

fn is_virtual_type(mapping: &RowMapping, type_id: &str) -> bool {
    mapping
        .edges
        .iter()
        .any(|e| e.is_virtual && e.type_id.as_ref().is_some_and(|t| t.0 == type_id))
}

fn apply_path(
    mapping: &RowMapping,
    scope: &SourceScope,
    row: &Row<'_>,
    col: &str,
    b: &mut Builder,
) {
    let cell = row.get(col);
    if cell.is_null() {
        return;
    }
    let edges_cell = mapping
        .path_edge_keys_column
        .as_ref()
        .map(|c| row.get(c).clone())
        .unwrap_or(Value::Null);
    let mut path = DeltaPath {
        nodes: Vec::new(),
        edges: Vec::new(),
    };
    if let Some(ids) = json_list(cell) {
        // Cypher lists: ids, labels, relationship ids/types/start ids.
        let list = |c: &Option<String>| c.as_ref().and_then(|c| json_list(row.get(c)));
        let labels = list(&mapping.path_node_types_column).unwrap_or_default();
        let fallback = mapping.nodes.first().and_then(|n| n.type_id.clone());
        for (i, id) in ids.iter().enumerate() {
            let Some(id_text) = cell_text(id) else {
                return;
            };
            let Some(t) = labels
                .get(i)
                .and_then(cell_text)
                .map(TypeId)
                .or_else(|| fallback.clone())
            else {
                return;
            };
            path.nodes.push(NodeIdentity::new(
                scope.clone(),
                t.0,
                vec![KeyValue::Opaque(id_text)],
            ));
        }
        let edge_ids = json_list(&edges_cell).unwrap_or_default();
        let types = list(&mapping.path_edge_types_column).unwrap_or_default();
        let starts = list(&mapping.path_edge_sources_column).unwrap_or_default();
        for (i, id) in edge_ids.iter().enumerate() {
            let (Some(a), Some(z)) = (path.nodes.get(i), path.nodes.get(i + 1)) else {
                break;
            };
            let reversed = starts
                .get(i)
                .and_then(cell_text)
                .is_some_and(|s| KeyValue::Opaque(s) != a.key[0]);
            let (s, t) = if reversed { (z, a) } else { (a, z) };
            let type_id = TypeId(types.get(i).and_then(cell_text).unwrap_or_default());
            path.edges.push(edge_identity(
                scope,
                false,
                &type_id,
                vec![KeyValue::Opaque(cell_text(id).unwrap_or_default())],
                s.clone(),
                t.clone(),
            ));
        }
    } else if let Some(text) = cell_text(cell) {
        for el in split_path_elements(&text) {
            let Some(t) = el.type_id else {
                return;
            };
            path.nodes.push(NodeIdentity::new(scope.clone(), t, el.key));
        }
        let edges_text = cell_text(&edges_cell).unwrap_or_default();
        for (i, el) in split_path_elements(&edges_text).into_iter().enumerate() {
            let (Some(a), Some(z)) = (path.nodes.get(i), path.nodes.get(i + 1)) else {
                break;
            };
            let (s, t) = if el.reversed { (z, a) } else { (a, z) };
            let type_id = TypeId(el.type_id.unwrap_or_default());
            let virtual_ = is_virtual_type(mapping, &type_id.0);
            path.edges.push(edge_identity(
                scope,
                virtual_,
                &type_id,
                el.key,
                s.clone(),
                t.clone(),
            ));
        }
    }
    if path.nodes.is_empty() || path.edges.len() + 1 != path.nodes.len() {
        return;
    }
    for n in &path.nodes {
        b.add_bare_node(n);
    }
    for e in &path.edges {
        b.add_edge(DeltaEdge {
            id: e.clone(),
            type_id: TypeId(e.type_id().to_string()),
            properties: Map::new(),
        });
    }
    if !b.delta.paths.contains(&path) {
        b.delta.paths.push(path);
    }
}
