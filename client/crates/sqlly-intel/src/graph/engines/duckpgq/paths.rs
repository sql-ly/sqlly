//! Paths and result graphs on DuckPGQ (features 10, 11 and 12 on DuckDB).
//!
//! DuckPGQ's path functions return row ids, not keys:
//! `vertices(p)` is the list of vertex-table row ids along the path,
//! `edges(p)` the edge-table row ids, and `element_id(p)` both, alternating
//! (`[v0, e0, v1, e1, v2]`). Two ways to turn them into a drawable path:
//!
//! - [`shortest_path_query`] generates an `ANY SHORTEST` query that joins
//!   the row ids back to their rows inside DuckDB and returns each path as
//!   two JSON lists of rows; [`PathSpec::decode`] reads them.
//! - For a query the user wrote, [`detect_rowid_paths`] finds the
//!   `vertices(p)` / `edges(p)` / `element_id(p)` columns,
//!   [`RowidPaths::lookup_queries`] fetches the rows those ids point at, and
//!   [`RowidPaths::decode`] builds the paths.
//!
//! Node and edge ids follow the shared scheme (`"{alias}:{key}"`, and
//! `"{label}:{source}->{target}"` for keyless edges), so a path merges with
//! expand results and the user's own projected columns.
//!
//! `COLUMNS (a, e)` returns whole rows as STRUCTs, which the DuckDB driver
//! renders as JSON objects; [`flatten_element_structs`] spreads them into
//! `a.col` columns so the shared [`infer_bindings`] can read them.

use super::check::{column_items, graph_table_calls, has_quantifier};
use super::{quote_ident, sql_string};
use crate::graph::catalog::{CatalogQuery, CatalogResult, result_by_id};
use crate::graph::result::{
    GraphEdge, GraphNode, GraphPath, GraphResult, cell_to_value, extract_graph, infer_bindings,
    node_id,
};
use crate::graph::sqlgen::{ExpandDirection, GraphGenError, GraphSqlGen};
use serde_json::{Map, Value};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::pattern::{GraphPattern, PathElement, VariableKind, walk};
use sqlly_lang::graph::{EdgeTable, PropertyGraph, VertexTable, name_eq};
use std::collections::HashMap;

// ---- table shapes --------------------------------------------------------

/// What a path's vertex and edge rows look like.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathSpec {
    pub vertex_alias: String,
    pub vertex_label: Option<String>,
    pub vertex_key: Vec<String>,
    pub vertex_columns: Vec<String>,
    pub edge_alias: String,
    pub edge_label: Option<String>,
    pub edge_key: Vec<String>,
    /// Edge columns referencing the source / destination vertex.
    pub edge_source: Vec<String>,
    pub edge_destination: Vec<String>,
    /// Vertex columns those reference (in the same order).
    pub source_vertex_columns: Vec<String>,
    pub destination_vertex_columns: Vec<String>,
    pub edge_columns: Vec<String>,
}

fn push_unique(out: &mut Vec<String>, c: &str) {
    if !out.iter().any(|x| name_eq(x, c)) {
        out.push(c.to_string());
    }
}

impl PathSpec {
    pub fn new(v: &VertexTable, e: &EdgeTable) -> Result<Self, GraphGenError> {
        if v.key.is_empty() {
            return Err(GraphGenError::KeyArity);
        }
        let c = e.connections.first().ok_or_else(|| {
            GraphGenError::InvalidModel(format!("edge table {} has no endpoints", e.alias))
        })?;
        let vcols = |explicit: &[String]| {
            if explicit.is_empty() {
                v.key.clone()
            } else {
                explicit.to_vec()
            }
        };
        let mut vertex_columns = v.key.clone();
        for p in v.labels.iter().flat_map(|l| &l.properties) {
            push_unique(&mut vertex_columns, &p.name);
        }
        let mut edge_columns = e.key.clone();
        for col in c
            .source
            .edge_columns
            .iter()
            .chain(&c.destination.edge_columns)
        {
            push_unique(&mut edge_columns, col);
        }
        for p in e.labels.iter().flat_map(|l| &l.properties) {
            push_unique(&mut edge_columns, &p.name);
        }
        let source_vertex_columns = vcols(&c.source.vertex_columns);
        let destination_vertex_columns = vcols(&c.destination.vertex_columns);
        for col in source_vertex_columns
            .iter()
            .chain(&destination_vertex_columns)
        {
            push_unique(&mut vertex_columns, col);
        }
        Ok(PathSpec {
            vertex_alias: v.alias.clone(),
            vertex_label: v.labels.first().map(|l| l.name.clone()),
            vertex_key: v.key.clone(),
            vertex_columns,
            edge_alias: e.alias.clone(),
            edge_label: e.labels.first().map(|l| l.name.clone()),
            edge_key: e.key.clone(),
            edge_source: c.source.edge_columns.clone(),
            edge_destination: c.destination.edge_columns.clone(),
            source_vertex_columns,
            destination_vertex_columns,
            edge_columns,
        })
    }

    /// `{'a': t.a, 'b': t.b}` over `columns` of table alias `t`.
    fn struct_expr(alias: &str, columns: &[String]) -> String {
        let fields: Vec<String> = columns
            .iter()
            .map(|c| format!("{}: {alias}.{}", sql_string(c), quote_ident(c)))
            .collect();
        format!("{{{}}}", fields.join(", "))
    }

    fn node_from(&self, row: &Map<String, Value>) -> GraphNode {
        let key: Vec<Value> = self
            .vertex_key
            .iter()
            .map(|k| get_ci(row, k).cloned().unwrap_or(Value::Null))
            .collect();
        GraphNode {
            id: node_id(&self.vertex_alias, &key),
            labels: self.vertex_label.iter().cloned().collect(),
            properties: row.clone(),
            rows: Vec::new(),
        }
    }

    /// Build one path from its vertex rows and edge rows, in path order.
    fn build(
        &self,
        out: &mut GraphResult,
        row: usize,
        vertices: &[Map<String, Value>],
        edges: &[Map<String, Value>],
    ) {
        let mut node_ids = Vec::with_capacity(vertices.len());
        for v in vertices {
            let mut n = self.node_from(v);
            n.rows = vec![row];
            node_ids.push(n.id.clone());
            out.upsert_node(n);
        }
        let mut edge_ids = Vec::with_capacity(edges.len());
        for (i, e) in edges.iter().enumerate() {
            let (Some(a), Some(b)) = (vertices.get(i), vertices.get(i + 1)) else {
                break;
            };
            let refs = |cols: &[String]| -> Vec<Value> {
                cols.iter()
                    .map(|c| get_ci(e, c).cloned().unwrap_or(Value::Null))
                    .collect()
            };
            let vals = |v: &Map<String, Value>, cols: &[String]| -> Vec<Value> {
                cols.iter()
                    .map(|c| get_ci(v, c).cloned().unwrap_or(Value::Null))
                    .collect()
            };
            // Walking forward along the edge, or against it (`<-[]-`, `-[]-`).
            let forward = refs(&self.edge_source) == vals(a, &self.source_vertex_columns)
                && refs(&self.edge_destination) == vals(b, &self.destination_vertex_columns);
            let (source, target) = if forward {
                (node_ids[i].clone(), node_ids[i + 1].clone())
            } else {
                (node_ids[i + 1].clone(), node_ids[i].clone())
            };
            let id = if self.edge_key.is_empty() {
                format!(
                    "{}:{source}->{target}",
                    self.edge_label.as_deref().unwrap_or(&self.edge_alias)
                )
            } else {
                node_id(
                    &self.edge_alias,
                    &self
                        .edge_key
                        .iter()
                        .map(|k| get_ci(e, k).cloned().unwrap_or(Value::Null))
                        .collect::<Vec<_>>(),
                )
            };
            edge_ids.push(id.clone());
            out.upsert_edge(GraphEdge {
                id,
                label: self.edge_label.clone(),
                source,
                target,
                properties: e.clone(),
                rows: vec![row],
            });
        }
        if !node_ids.is_empty() {
            out.paths.push(GraphPath {
                nodes: node_ids,
                edges: edge_ids,
                row,
            });
        }
    }
}

fn get_ci<'a>(m: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    m.get(key)
        .or_else(|| m.iter().find(|(k, _)| name_eq(k, key)).map(|(_, v)| v))
}

fn json_objects(cell: Option<&CellValue>) -> Vec<Map<String, Value>> {
    let Some(CellValue::String(text)) = cell else {
        return Vec::new();
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Array(items)) => items
            .into_iter()
            .filter_map(|v| match v {
                Value::Object(o) => Some(o),
                _ => None,
            })
            .collect(),
        _ => Vec::new(),
    }
}

/// A list-of-integers cell (`[0, 2, 5]`).
pub fn rowid_list(cell: Option<&CellValue>) -> Option<Vec<i64>> {
    let CellValue::String(text) = cell? else {
        return None;
    };
    match serde_json::from_str::<Value>(text).ok()? {
        Value::Array(items) => items.iter().map(Value::as_i64).collect(),
        _ => None,
    }
}

fn column_index(columns: &[ResultColumn], name: &str) -> Option<usize> {
    let squash = |s: &str| -> String {
        s.chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase()
    };
    let wanted = squash(name);
    columns
        .iter()
        .position(|c| c.name == name)
        .or_else(|| columns.iter().position(|c| squash(&c.name) == wanted))
}

// ---- generated shortest path ---------------------------------------------

/// "Show me the shortest path from this vertex" (feature 12).
#[derive(Debug, Clone, PartialEq)]
pub struct ShortestPathRequest {
    /// Vertex table alias both ends belong to (DuckPGQ walks one vertex
    /// table per variable-length pattern).
    pub vertex_table: String,
    pub from_key: Vec<Value>,
    /// `None`: shortest paths to every reachable vertex.
    pub to_key: Option<Vec<Value>>,
    /// Edge table alias; `None` picks the first edge table from the vertex
    /// table to itself.
    pub edge_table: Option<String>,
    pub direction: ExpandDirection,
    /// `None`: unbounded (`+`).
    pub max_hops: Option<u32>,
    pub limit: u32,
}

/// A generated path query and how to read it.
#[derive(Debug, Clone, PartialEq)]
pub struct PathQuery {
    pub sql: String,
    pub spec: PathSpec,
}

pub const PATH_VERTICES_COLUMN: &str = "path_vertices";
pub const PATH_EDGES_COLUMN: &str = "path_edges";
pub const HOPS_COLUMN: &str = "hops";

fn self_edge<'a>(g: &'a PropertyGraph, v: &VertexTable) -> Option<&'a EdgeTable> {
    g.edge_tables.iter().find(|e| {
        e.connections.iter().any(|c| {
            name_eq(&c.source.vertex, &v.alias) && name_eq(&c.destination.vertex, &v.alias)
        })
    })
}

fn label_of(labels: &[sqlly_lang::graph::LabelDef]) -> Option<&str> {
    labels.first().map(|l| l.name.as_str())
}

pub fn shortest_path_query<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
    req: &ShortestPathRequest,
) -> Result<PathQuery, GraphGenError> {
    let v = g
        .vertex(&req.vertex_table)
        .ok_or_else(|| GraphGenError::UnknownVertex(req.vertex_table.clone()))?;
    let e = match &req.edge_table {
        Some(alias) => g
            .edge(alias)
            .ok_or_else(|| GraphGenError::InvalidModel(format!("unknown edge table `{alias}`")))?,
        None => self_edge(g, v).ok_or(GraphGenError::Unsupported)?,
    };
    if req.from_key.len() != v.key.len()
        || req.to_key.as_ref().is_some_and(|k| k.len() != v.key.len())
    {
        return Err(GraphGenError::KeyArity);
    }
    let spec = PathSpec::new(v, e)?;
    let vlabel = label_of(&v.labels).ok_or_else(|| {
        GraphGenError::InvalidModel(format!("vertex table {} has no label", v.alias))
    })?;
    let elabel = label_of(&e.labels).ok_or_else(|| {
        GraphGenError::InvalidModel(format!("edge table {} has no label", e.alias))
    })?;
    let cond = |var: &str, key: &[Value]| -> String {
        v.key
            .iter()
            .zip(key)
            .map(|(k, val)| format!("{var}.{} = {}", quote_ident(k), gen_.literal(val)))
            .collect::<Vec<_>>()
            .join(" AND ")
    };
    let quant = match req.max_hops {
        Some(n) => format!("{{1,{}}}", n.max(1)),
        None => "+".to_string(),
    };
    let edge = format!("[e:{}]", quote_ident(elabel));
    let vl = quote_ident(vlabel);
    let start = format!("(a:{vl} WHERE {})", cond("a", &req.from_key));
    // Without a target, every other vertex; DuckPGQ would otherwise also
    // return the start vertex reached through a cycle.
    let end = match &req.to_key {
        Some(k) => format!("(b:{vl} WHERE {})", cond("b", k)),
        None => format!("(b:{vl} WHERE NOT ({}))", cond("b", &req.from_key)),
    };
    // DuckPGQ cannot search `<-[]-` paths with a path variable ("Cannot do
    // shortest path for edge type MATCH_EDGE_LEFT"), so an incoming search
    // is written forwards from the far end and its lists read backwards.
    let (pattern, order) = match req.direction {
        ExpandDirection::Outgoing => (format!("{start}-{edge}->{quant}{end}"), "u.i"),
        ExpandDirection::Both => (format!("{start}-{edge}-{quant}{end}"), "u.i"),
        ExpandDirection::Incoming => (format!("{end}-{edge}->{quant}{start}"), "u.i DESC"),
    };
    let lookup = |list: &str, alias: &str, table: &str, columns: &[String]| {
        format!(
            "(SELECT list({} ORDER BY {order}) FROM (SELECT unnest(r.{list}) AS rid, generate_subscripts(r.{list}, 1) AS i) u JOIN {table} {alias} ON {alias}.rowid = u.rid)",
            PathSpec::struct_expr(alias, columns)
        )
    };
    let sql = format!(
        "WITH r AS (\n  FROM GRAPH_TABLE ({graph}\n    MATCH p = ANY SHORTEST {pattern}\n    COLUMNS (path_length(p) AS {HOPS_COLUMN}, vertices(p) AS vertex_rowids, edges(p) AS edge_rowids)\n  )\n  ORDER BY {HOPS_COLUMN}\n  LIMIT {limit}\n)\nSELECT r.{HOPS_COLUMN},\n  {vlist} AS {PATH_VERTICES_COLUMN},\n  {elist} AS {PATH_EDGES_COLUMN}\nFROM r\nORDER BY r.{HOPS_COLUMN}",
        graph = gen_.table_name(&g.qualified_name()),
        limit = req.limit.max(1),
        vlist = lookup(
            "vertex_rowids",
            "v",
            &gen_.table_name(&v.table),
            &spec.vertex_columns
        ),
        elist = lookup(
            "edge_rowids",
            "x",
            &gen_.table_name(&e.table),
            &spec.edge_columns
        ),
    );
    Ok(PathQuery { sql, spec })
}

impl PathSpec {
    /// Read a [`shortest_path_query`] result: one path per row.
    pub fn decode(&self, columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> GraphResult {
        let mut out = GraphResult::default();
        let vi = column_index(columns, PATH_VERTICES_COLUMN);
        let ei = column_index(columns, PATH_EDGES_COLUMN);
        for (r, row) in rows.iter().enumerate() {
            let vertices = json_objects(vi.and_then(|i| row.get(i)));
            let edges = json_objects(ei.and_then(|i| row.get(i)));
            self.build(&mut out, r, &vertices, &edges);
        }
        out
    }
}

// ---- user queries with row-id lists ----------------------------------------

/// The path-function columns of one path variable in a user's query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowidPaths {
    pub spec: PathSpec,
    pub vertex_table: sqlly_lang::graph::TableRef,
    pub edge_table: sqlly_lang::graph::TableRef,
    pub vertices_column: Option<String>,
    pub edges_column: Option<String>,
    /// `element_id(p)`: vertex and edge row ids alternating.
    pub element_id_column: Option<String>,
}

/// Find `vertices(p)`, `edges(p)` and `element_id(p)` columns for every
/// variable-length path over `g` in `sql` that the result carries.
pub fn detect_rowid_paths(
    sql: &str,
    columns: &[ResultColumn],
    g: &PropertyGraph,
) -> Vec<RowidPaths> {
    let mut out = Vec::new();
    for call in graph_table_calls(sql) {
        let Some((graph_name, _)) = &call.graph_name else {
            continue;
        };
        let base = graph_name.rsplit('.').next().unwrap_or(graph_name);
        if !name_eq(base.trim_matches('"'), &g.name) {
            continue;
        }
        let Some(cols_span) = call.columns_span else {
            continue;
        };
        let items = column_items(sql, cols_span);
        let pattern = &call.pattern.pattern;
        for path in &pattern.paths {
            let Some(var) = &path.variable else {
                continue;
            };
            let find = |f: &str| {
                items.iter().find_map(|it| {
                    let (func, arg) = it.call()?;
                    (func == f && name_eq(&arg, &var.name))
                        .then(|| it.output_name())
                        .filter(|n| column_index(columns, n).is_some())
                })
            };
            let vertices_column = find("vertices");
            let edges_column = find("edges");
            let element_id_column = find("element_id");
            if vertices_column.is_none() && element_id_column.is_none() {
                continue;
            }
            let Some((v, e)) = path_tables(&path.elements, g) else {
                continue;
            };
            let Ok(spec) = PathSpec::new(v, e) else {
                continue;
            };
            out.push(RowidPaths {
                spec,
                vertex_table: v.table.clone(),
                edge_table: e.table.clone(),
                vertices_column,
                edges_column,
                element_id_column,
            });
        }
    }
    out
}

/// The vertex and edge tables a single-table variable-length path walks.
fn path_tables<'a>(
    elements: &[PathElement],
    g: &'a PropertyGraph,
) -> Option<(&'a VertexTable, &'a EdgeTable)> {
    let mut vlabel: Option<String> = None;
    let mut elabel: Option<String> = None;
    walk(elements, &mut |el| match el {
        PathElement::Vertex(v) if vlabel.is_none() => {
            vlabel = v
                .filler
                .label_expr()
                .and_then(|l| l.single())
                .map(str::to_string)
        }
        PathElement::Edge(e) if elabel.is_none() => {
            elabel = e
                .filler
                .label_expr()
                .and_then(|l| l.single())
                .map(str::to_string)
        }
        _ => {}
    });
    let v = match &vlabel {
        Some(l) => *g.vertex_tables_with_label(l).first()?,
        None => g.vertex_tables.first()?,
    };
    let e = match &elabel {
        Some(l) => *g.edge_tables_with_label(l).first()?,
        None => self_edge(g, v)?,
    };
    Some((v, e))
}

pub const ROWID_COLUMN: &str = "__sqlly_rowid";
const LOOKUP_CHUNK: usize = 5000;

impl RowidPaths {
    /// `(vertex row ids, edge row ids)` of one result row, in path order.
    pub fn row_ids(&self, columns: &[ResultColumn], row: &[CellValue]) -> (Vec<i64>, Vec<i64>) {
        let cell = |name: &Option<String>| {
            name.as_deref()
                .and_then(|n| column_index(columns, n))
                .and_then(|i| rowid_list(row.get(i)))
        };
        if let Some(v) = cell(&self.vertices_column) {
            return (v, cell(&self.edges_column).unwrap_or_default());
        }
        let all = cell(&self.element_id_column).unwrap_or_default();
        let vertices = all.iter().step_by(2).copied().collect();
        let edges = all.iter().skip(1).step_by(2).copied().collect();
        (vertices, edges)
    }

    fn ids(&self, columns: &[ResultColumn], rows: &[Vec<CellValue>]) -> (Vec<i64>, Vec<i64>) {
        let mut vs = Vec::new();
        let mut es = Vec::new();
        for row in rows {
            let (v, e) = self.row_ids(columns, row);
            vs.extend(v);
            es.extend(e);
        }
        vs.sort_unstable();
        vs.dedup();
        es.sort_unstable();
        es.dedup();
        (vs, es)
    }

    /// Queries fetching every row the result's row ids point at. Query ids
    /// are `{prefix}.v.{n}` / `{prefix}.e.{n}`.
    pub fn lookup_queries(
        &self,
        prefix: &str,
        columns: &[ResultColumn],
        rows: &[Vec<CellValue>],
    ) -> Vec<CatalogQuery> {
        let (vs, es) = self.ids(columns, rows);
        let table = |t: &sqlly_lang::graph::TableRef| match &t.schema {
            Some(s) => format!("{}.{}", quote_ident(s), quote_ident(&t.name)),
            None => quote_ident(&t.name),
        };
        let mut out = Vec::new();
        let mut push =
            |kind: &str, ids: &[i64], t: &sqlly_lang::graph::TableRef, cols: &[String]| {
                let select: Vec<String> = cols.iter().map(|c| quote_ident(c)).collect();
                for (n, chunk) in ids.chunks(LOOKUP_CHUNK).enumerate() {
                    let list: Vec<String> = chunk.iter().map(i64::to_string).collect();
                    out.push(CatalogQuery::new(
                        &format!("{prefix}.{kind}.{n}"),
                        format!(
                            "SELECT rowid AS {ROWID_COLUMN}, {} FROM {} WHERE rowid IN ({})",
                            select.join(", "),
                            table(t),
                            list.join(", ")
                        ),
                    ));
                }
            };
        push("v", &vs, &self.vertex_table, &self.spec.vertex_columns);
        push("e", &es, &self.edge_table, &self.spec.edge_columns);
        out
    }

    /// Build paths from the result and the [`Self::lookup_queries`] answers.
    pub fn decode(
        &self,
        prefix: &str,
        columns: &[ResultColumn],
        rows: &[Vec<CellValue>],
        lookups: &[CatalogResult<'_>],
    ) -> GraphResult {
        let index = |kind: &str| -> HashMap<i64, Map<String, Value>> {
            let mut map = HashMap::new();
            for n in 0.. {
                let Some(r) = result_by_id(lookups, &format!("{prefix}.{kind}.{n}")) else {
                    break;
                };
                let Some(ri) = r.column(ROWID_COLUMN) else {
                    continue;
                };
                for row in r.rows {
                    let Some(id) = row.get(ri).and_then(|c| match c {
                        CellValue::I64(n) => Some(*n),
                        CellValue::String(s) => s.parse().ok(),
                        _ => None,
                    }) else {
                        continue;
                    };
                    let mut obj = Map::new();
                    for (ci, col) in r.columns.iter().enumerate() {
                        if ci != ri {
                            obj.insert(
                                col.name.clone(),
                                row.get(ci).map(cell_to_value).unwrap_or(Value::Null),
                            );
                        }
                    }
                    map.insert(id, obj);
                }
            }
            map
        };
        let vmap = index("v");
        let emap = index("e");
        let mut out = GraphResult::default();
        for (r, row) in rows.iter().enumerate() {
            let (vids, eids) = self.row_ids(columns, row);
            let vertices: Option<Vec<Map<String, Value>>> =
                vids.iter().map(|id| vmap.get(id).cloned()).collect();
            let Some(vertices) = vertices else {
                continue; // a row id we could not resolve: skip the path.
            };
            let edges: Vec<Map<String, Value>> =
                eids.iter().filter_map(|id| emap.get(id).cloned()).collect();
            if edges.len() != eids.len() {
                continue;
            }
            self.spec.build(&mut out, r, &vertices, &edges);
        }
        out
    }
}

// ---- whole user results ------------------------------------------------------

/// Spread STRUCT columns named after a pattern's vertex/edge variables
/// (`COLUMNS (a, e)`) into `a.col` columns.
pub fn flatten_element_structs(
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    pattern: &GraphPattern,
) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let decls = pattern.variables();
    let is_element = |name: &str| {
        decls
            .iter()
            .any(|d| d.kind != VariableKind::Path && name_eq(&d.name, name))
    };
    // Field names per struct column, from the first non-null object.
    let mut plan: Vec<Option<Vec<String>>> = Vec::with_capacity(columns.len());
    for (i, c) in columns.iter().enumerate() {
        let fields = is_element(&c.name)
            .then(|| {
                rows.iter().find_map(|r| match r.get(i) {
                    Some(CellValue::String(s)) => match serde_json::from_str::<Value>(s) {
                        Ok(Value::Object(o)) => Some(o.keys().cloned().collect::<Vec<_>>()),
                        _ => None,
                    },
                    _ => None,
                })
            })
            .flatten();
        plan.push(fields);
    }
    if plan.iter().all(Option::is_none) {
        return (columns.to_vec(), rows.to_vec());
    }
    let mut out_cols = Vec::new();
    for (c, fields) in columns.iter().zip(&plan) {
        match fields {
            Some(fs) => {
                for f in fs {
                    out_cols.push(ResultColumn {
                        name: format!("{}.{f}", c.name),
                        data_type: String::new(),
                        nullable: true,
                    });
                }
            }
            None => out_cols.push(c.clone()),
        }
    }
    let out_rows = rows
        .iter()
        .map(|row| {
            let mut out = Vec::with_capacity(out_cols.len());
            for (i, fields) in plan.iter().enumerate() {
                let cell = row.get(i).cloned().unwrap_or(CellValue::Null);
                match fields {
                    Some(fs) => {
                        let obj = match &cell {
                            CellValue::String(s) => match serde_json::from_str::<Value>(s) {
                                Ok(Value::Object(o)) => o,
                                _ => Map::new(),
                            },
                            _ => Map::new(),
                        };
                        for f in fs {
                            out.push(json_cell(obj.get(f)));
                        }
                    }
                    None => out.push(cell),
                }
            }
            out
        })
        .collect();
    (out_cols, out_rows)
}

fn json_cell(v: Option<&Value>) -> CellValue {
    match v {
        None | Some(Value::Null) => CellValue::Null,
        Some(Value::Bool(b)) => CellValue::Bool(*b),
        Some(Value::Number(n)) => match n.as_i64() {
            Some(i) => CellValue::I64(i),
            None => n.as_f64().map_or(CellValue::Null, CellValue::F64),
        },
        Some(Value::String(s)) => CellValue::String(s.clone()),
        Some(other) => CellValue::String(other.to_string()),
    }
}

/// The first `GRAPH_TABLE` pattern over `g` in `sql`, if any.
pub fn first_pattern(sql: &str, g: &PropertyGraph) -> Option<GraphPattern> {
    graph_table_calls(sql).into_iter().find_map(|c| {
        let (name, _) = c.graph_name.as_ref()?;
        let base = name.rsplit('.').next().unwrap_or(name);
        name_eq(base.trim_matches('"'), &g.name).then_some(c.pattern.pattern)
    })
}

/// A user's DuckPGQ result as a graph: STRUCT element columns flattened,
/// pattern-based bindings, and any `vertices(p)`/`edges(p)` paths resolved
/// through `lookups` (answers to [`RowidPaths::lookup_queries`] with prefix
/// `"duckpgq.path.{n}"` for the n-th entry of [`detect_rowid_paths`]).
pub fn user_result_graph(
    sql: &str,
    columns: &[ResultColumn],
    rows: &[Vec<CellValue>],
    g: &PropertyGraph,
    lookups: &[CatalogResult<'_>],
) -> GraphResult {
    let pattern = first_pattern(sql, g);
    let (cols, flat_rows) = match &pattern {
        Some(p) => flatten_element_structs(columns, rows, p),
        None => (columns.to_vec(), rows.to_vec()),
    };
    // Path columns hold row ids, not elements: keep them out of inference.
    let paths = detect_rowid_paths(sql, columns, g);
    let mut bindings = infer_bindings(
        &cols,
        flat_rows.first().map(Vec::as_slice),
        pattern.as_ref(),
        Some(g),
    );
    // A quantified hop (`-[k]->{1,3}`) is a path, not one edge from `a` to
    // `b`: drop the edge the shared inference would draw for it.
    if let Some(p) = &pattern {
        let quantified: Vec<String> = p
            .hops()
            .into_iter()
            .enumerate()
            .filter(|(_, h)| h.edge.quantifier.is_some())
            .map(|(i, h)| {
                h.edge
                    .filler
                    .variable
                    .as_ref()
                    .map_or_else(|| format!("_e{i}"), |v| v.name.clone())
            })
            .collect();
        bindings.elements.retain(|b| {
            b.kind != crate::graph::result::ElementKind::Edge
                || !quantified.iter().any(|q| name_eq(q, &b.variable))
        });
    }
    bindings.path_columns.retain(|c| {
        !paths.iter().any(|p| {
            [&p.vertices_column, &p.edges_column, &p.element_id_column]
                .iter()
                .any(|x| x.as_deref().is_some_and(|x| name_eq(x, c)))
        })
    });
    let mut out = extract_graph(&cols, &flat_rows, &bindings);
    for (n, p) in paths.iter().enumerate() {
        out.merge(p.decode(&path_prefix(n), columns, rows, lookups), 0);
    }
    out
}

/// Lookup-query prefix for the n-th detected path in [`user_result_graph`].
pub fn path_prefix(n: usize) -> String {
    format!("duckpgq.path.{n}")
}

/// Whether `sql` has a variable-length pattern (so paths may come back).
pub fn has_variable_length_path(sql: &str) -> bool {
    graph_table_calls(sql)
        .iter()
        .any(|c| has_quantifier(&c.pattern.pattern))
}
