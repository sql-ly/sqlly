//! Oracle overrides of the [`GraphSqlGen`] defaults.
//!
//! - Expand (feature 11): the relational next-hop query, but properties
//!   backed by an expression or a differently named column (`cname AS
//!   title`, `UPPER(nm) AS unm`) are read through a one-table inline view,
//!   because the default reads every property as a column of that name.
//!   Without such properties the SQL is the default's.
//! - Index advice (feature 19): Oracle does not index foreign key columns on
//!   its own, so edge endpoints are the usual full-scan culprits. Names are
//!   upper-case and unquoted (`IX_KNOWS_SRC`), within the 128-byte limit.
//!   Vertex keys that no index leads with are flagged too: a graph `KEY`
//!   need not be the primary key.

use super::catalog::{oracle_ident, same_table};
use crate::graph::result::{ElementBinding, ElementKind, IdSource, LabelSource, ResultBindings};
use crate::graph::sqlgen::{
    ExistingIndex, ExpandDirection, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen,
    IndexAdvice, IndexReason, relational_index_advice,
};
use serde_json::Value;
use sqlly_lang::graph::{
    EdgeEndpoint, EdgeTable, LabelDef, PropertyDef, PropertyGraph, TableRef, VertexTable, name_eq,
};

/// Oracle's identifier limit (23ai: 128 bytes).
pub const MAX_IDENT_BYTES: usize = 128;

fn push_unique(list: &mut Vec<String>, name: &str) {
    if !list.iter().any(|x| name_eq(x, name)) {
        list.push(name.to_string());
    }
}

fn first_label(labels: &[LabelDef]) -> LabelSource {
    match labels.first() {
        Some(l) => LabelSource::Fixed(l.name.clone()),
        None => LabelSource::None,
    }
}

fn label_properties(labels: &[LabelDef]) -> Vec<&PropertyDef> {
    let mut out: Vec<&PropertyDef> = Vec::new();
    for p in labels.iter().flat_map(|l| &l.properties) {
        if !out.iter().any(|x| name_eq(&x.name, &p.name)) {
            out.push(p);
        }
    }
    out
}

/// One side (edge or neighbour) of an expand query: the `FROM` source and
/// the `(output name, projected expression)` list.
struct Side {
    from: String,
    /// Output names, in order.
    names: Vec<String>,
}

/// Columns `raw` plus label properties. With computed properties the source
/// becomes `(SELECT raw…, expr AS prop… FROM table)`, otherwise the table.
fn side<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    table: &TableRef,
    raw: &[String],
    labels: &[LabelDef],
) -> Side {
    let props = label_properties(labels);
    let mut names: Vec<String> = raw.to_vec();
    let mut computed: Vec<(&str, &str)> = Vec::new();
    for p in &props {
        if names.iter().any(|n| name_eq(n, &p.name)) {
            continue; // a key/endpoint column of that name wins
        }
        names.push(p.name.clone());
        if let Some(expr) = &p.expression {
            computed.push((&p.name, expr));
        }
    }
    let from = if computed.is_empty() {
        gen_.table_name(table)
    } else {
        let items: Vec<String> = names
            .iter()
            .map(|n| match computed.iter().find(|(c, _)| name_eq(c, n)) {
                Some((_, expr)) => format!("{expr} AS {}", gen_.quote_ident(n)),
                None => gen_.quote_ident(n),
            })
            .collect();
        format!(
            "(SELECT {} FROM {})",
            items.join(", "),
            gen_.table_name(table)
        )
    };
    Side { from, names }
}

fn endpoint_vertex_columns<'a>(v: &'a VertexTable, end: &'a EdgeEndpoint) -> &'a [String] {
    if end.vertex_columns.is_empty() {
        &v.key
    } else {
        &end.vertex_columns
    }
}

/// Next-hop queries for Oracle. Same result shape (`start`/`n`/`e`
/// bindings, `e__*`/`n__*` columns) as the default, so expands merge onto
/// the nodes already shown.
pub fn expand_queries<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
    req: &ExpandRequest,
) -> Result<Vec<GeneratedQuery>, GraphGenError> {
    let start = g
        .vertex(&req.vertex_table)
        .ok_or_else(|| GraphGenError::UnknownVertex(req.vertex_table.clone()))?;
    if start.key.is_empty() || req.key.len() != start.key.len() {
        return Err(GraphGenError::KeyArity);
    }
    let mut out = Vec::new();
    for e in &g.edge_tables {
        if !req.edge_labels.is_empty()
            && !e
                .labels
                .iter()
                .any(|l| req.edge_labels.iter().any(|w| name_eq(w, &l.name)))
        {
            continue;
        }
        for c in &e.connections {
            let mut sides = Vec::new();
            if req.direction != ExpandDirection::Incoming && name_eq(&c.source.vertex, &start.alias)
            {
                sides.push((&c.source, &c.destination, true));
            }
            if req.direction != ExpandDirection::Outgoing
                && name_eq(&c.destination.vertex, &start.alias)
            {
                sides.push((&c.destination, &c.source, false));
            }
            for (near, far, outgoing) in sides {
                let Some(other) = g.vertex(&far.vertex) else {
                    continue;
                };
                if near.edge_columns.is_empty() || far.edge_columns.is_empty() {
                    continue;
                }
                out.push(expand_one(gen_, req, start, e, near, far, other, outgoing));
            }
        }
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
fn expand_one<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    req: &ExpandRequest,
    start: &VertexTable,
    e: &EdgeTable,
    near: &EdgeEndpoint,
    far: &EdgeEndpoint,
    other: &VertexTable,
    outgoing: bool,
) -> GeneratedQuery {
    let q = |s: &str| gen_.quote_ident(s);
    let mut edge_raw = e.key.clone();
    for c in near.edge_columns.iter().chain(&far.edge_columns) {
        push_unique(&mut edge_raw, c);
    }
    let far_vertex_cols = endpoint_vertex_columns(other, far);
    let mut node_raw = other.key.clone();
    for c in far_vertex_cols {
        push_unique(&mut node_raw, c);
    }
    let es = side(gen_, &e.table, &edge_raw, &e.labels);
    let ns = side(gen_, &other.table, &node_raw, &other.labels);

    let mut select = Vec::new();
    let mut edge_props = Vec::new();
    for c in &es.names {
        select.push(format!("e.{} AS {}", q(c), q(&format!("e__{c}"))));
        edge_props.push((c.clone(), format!("e__{c}")));
    }
    let mut node_props = Vec::new();
    for c in &ns.names {
        select.push(format!("n.{} AS {}", q(c), q(&format!("n__{c}"))));
        node_props.push((c.clone(), format!("n__{c}")));
    }
    let join: Vec<String> = far_vertex_cols
        .iter()
        .zip(&far.edge_columns)
        .map(|(v, ec)| format!("n.{} = e.{}", q(v), q(ec)))
        .collect();
    let near_vertex_cols = endpoint_vertex_columns(start, near);
    let filter: Vec<String> = near
        .edge_columns
        .iter()
        .zip(near_vertex_cols)
        .filter_map(|(ec, vc)| {
            let idx = start.key.iter().position(|k| name_eq(k, vc))?;
            Some(format!(
                "e.{} = {}",
                q(ec),
                gen_.literal(req.key.get(idx).unwrap_or(&Value::Null))
            ))
        })
        .collect();
    let (prefix, suffix) = gen_.limit_clauses(req.limit.max(1));
    let sql = format!(
        "SELECT {prefix}{} FROM {} e JOIN {} n ON {} WHERE {}{suffix}",
        select.join(", "),
        es.from,
        ns.from,
        join.join(" AND "),
        if filter.is_empty() {
            "1 = 0".to_string()
        } else {
            filter.join(" AND ")
        },
    );
    let edge_id = if e.key.is_empty() {
        IdSource::Synthesized
    } else {
        IdSource::Columns(e.key.iter().map(|k| format!("e__{k}")).collect())
    };
    let (src, dst) = if outgoing {
        ("start", "n")
    } else {
        ("n", "start")
    };
    GeneratedQuery {
        sql,
        bindings: ResultBindings {
            elements: vec![
                ElementBinding {
                    variable: "start".to_string(),
                    kind: ElementKind::Node,
                    scope: start.alias.clone(),
                    id: IdSource::Constant(req.key.clone()),
                    label: first_label(&start.labels),
                    properties: Vec::new(),
                    endpoints: None,
                },
                ElementBinding {
                    variable: "n".to_string(),
                    kind: ElementKind::Node,
                    scope: other.alias.clone(),
                    id: IdSource::Columns(other.key.iter().map(|k| format!("n__{k}")).collect()),
                    label: first_label(&other.labels),
                    properties: node_props,
                    endpoints: None,
                },
                ElementBinding {
                    variable: "e".to_string(),
                    kind: ElementKind::Edge,
                    scope: e.alias.clone(),
                    id: edge_id,
                    label: first_label(&e.labels),
                    properties: edge_props,
                    endpoints: Some((src.to_string(), dst.to_string())),
                },
            ],
            json_columns: Vec::new(),
            path_columns: Vec::new(),
        },
    }
}

/// `IX_<TABLE>_<COLS>`, upper-case, cut to [`MAX_IDENT_BYTES`] on a char
/// boundary.
pub fn index_name(table: &str, columns: &[String]) -> String {
    let raw = format!("IX_{}_{}", table, columns.join("_")).to_uppercase();
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    while name.len() > MAX_IDENT_BYTES {
        name.pop();
    }
    name
}

fn index_ddl<G: GraphSqlGen + ?Sized>(gen_: &G, table: &TableRef, columns: &[String]) -> String {
    format!(
        "CREATE INDEX {} ON {} ({})",
        oracle_ident(&index_name(&table.name, columns)),
        gen_.table_name(table),
        columns
            .iter()
            .map(|c| gen_.quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    )
}

fn covered(existing: &[ExistingIndex], table: &TableRef, wanted: &[String]) -> bool {
    existing.iter().any(|ix| {
        same_table(&ix.table, table)
            && ix.columns.len() >= wanted.len()
            && ix.columns.iter().zip(wanted).all(|(a, b)| name_eq(a, b))
    })
}

pub fn index_advice<G: GraphSqlGen + ?Sized>(
    gen_: &G,
    g: &PropertyGraph,
    existing: &[ExistingIndex],
) -> Vec<IndexAdvice> {
    let mut out: Vec<IndexAdvice> = relational_index_advice(gen_, g, existing)
        .into_iter()
        .map(|mut a| {
            a.ddl = index_ddl(gen_, &a.table, &a.columns);
            a
        })
        .collect();
    for v in &g.vertex_tables {
        if v.key.is_empty() || covered(existing, &v.table, &v.key) {
            continue;
        }
        if out
            .iter()
            .any(|a| a.table == v.table && a.columns.len() == v.key.len())
        {
            continue;
        }
        out.push(IndexAdvice {
            table: v.table.clone(),
            columns: v.key.clone(),
            reason: IndexReason::VertexKey,
            ddl: index_ddl(gen_, &v.table, &v.key),
        });
    }
    out
}
