//! `CREATE PROPERTY GRAPH` in DuckPGQ's own order (features 7 and 8 on
//! DuckDB).
//!
//! DuckPGQ (checked on 2.0.1) differs from ISO SQL/PGQ:
//! - no `KEY (…)` clause; vertices are identified by the columns edges
//!   reference, so `REFERENCES t (cols)` always lists them explicitly;
//! - `PROPERTIES (…)` / `NO PROPERTIES` comes *before* `LABEL`;
//! - one label per element table;
//! - properties are plain columns (`expr AS name` is rejected unless `expr`
//!   is a column, and then the alias is ignored by queries).

use crate::graph::sqlgen::{GraphGenError, GraphSqlGen};
use sqlly_lang::graph::{LabelDef, PropertyGraph, TableRef, VertexTable, name_eq};

fn element_head<G: GraphSqlGen + ?Sized>(g: &G, alias: &str, table: &TableRef) -> String {
    let tn = g.table_name(table);
    if name_eq(alias, &table.name) {
        tn
    } else {
        format!("{tn} AS {}", g.quote_ident(alias))
    }
}

fn label_clause<G: GraphSqlGen + ?Sized>(
    g: &G,
    element: &str,
    labels: &[LabelDef],
) -> Result<String, GraphGenError> {
    let label = match labels {
        [] => return Ok(String::new()),
        [one] => one,
        _ => {
            return Err(GraphGenError::InvalidModel(format!(
                "DuckPGQ allows one label per element table; {element} has {}",
                labels.len()
            )));
        }
    };
    let props = if label.properties.is_empty() {
        "NO PROPERTIES".to_string()
    } else {
        let mut items = Vec::new();
        for p in &label.properties {
            match &p.expression {
                Some(expr) if !name_eq(expr.trim(), &p.name) => {
                    return Err(GraphGenError::InvalidModel(format!(
                        "DuckPGQ properties must be plain columns; {element}.{} is `{expr}`",
                        p.name
                    )));
                }
                _ => items.push(g.quote_ident(&p.name)),
            }
        }
        format!("PROPERTIES ({})", items.join(", "))
    };
    Ok(format!(" {props} LABEL {}", g.quote_ident(&label.name)))
}

fn reference<G: GraphSqlGen + ?Sized>(
    g: &G,
    vertex: &VertexTable,
    columns: &[String],
    edge: &str,
) -> Result<String, GraphGenError> {
    let cols = if columns.is_empty() {
        &vertex.key
    } else {
        columns
    };
    if cols.is_empty() {
        return Err(GraphGenError::InvalidModel(format!(
            "edge table {edge} references {} but neither names its columns nor has a vertex key",
            vertex.alias
        )));
    }
    let target = if name_eq(&vertex.alias, &vertex.table.name) {
        g.table_name(&vertex.table)
    } else {
        g.quote_ident(&vertex.alias)
    };
    Ok(format!(
        "{target} ({})",
        cols.iter()
            .map(|c| g.quote_ident(c))
            .collect::<Vec<_>>()
            .join(", ")
    ))
}

pub fn create_graph_ddl<G: GraphSqlGen + ?Sized>(
    g: &G,
    graph: &PropertyGraph,
) -> Result<String, GraphGenError> {
    if let Some(issue) = graph.validate().first() {
        return Err(GraphGenError::InvalidModel(format!("{issue:?}")));
    }
    let mut out = format!(
        "CREATE PROPERTY GRAPH {}\n  VERTEX TABLES (\n",
        g.table_name(&graph.qualified_name())
    );
    let mut vertices = Vec::new();
    for v in &graph.vertex_tables {
        vertices.push(format!(
            "    {}{}",
            element_head(g, &v.alias, &v.table),
            label_clause(g, &v.alias, &v.labels)?
        ));
    }
    out.push_str(&vertices.join(",\n"));
    out.push_str("\n  )");
    if !graph.edge_tables.is_empty() {
        out.push_str("\n  EDGE TABLES (\n");
        let mut edges = Vec::new();
        for e in &graph.edge_tables {
            let c = match e.connections.as_slice() {
                [one] => one,
                [] => {
                    return Err(GraphGenError::InvalidModel(format!(
                        "edge table {} has no source/destination",
                        e.alias
                    )));
                }
                _ => {
                    return Err(GraphGenError::InvalidModel(format!(
                        "DuckPGQ edge tables have one source and one destination; {} has {}",
                        e.alias,
                        e.connections.len()
                    )));
                }
            };
            let src = graph
                .vertex(&c.source.vertex)
                .ok_or_else(|| GraphGenError::UnknownVertex(c.source.vertex.clone()))?;
            let dst = graph
                .vertex(&c.destination.vertex)
                .ok_or_else(|| GraphGenError::UnknownVertex(c.destination.vertex.clone()))?;
            let list = |cols: &[String]| {
                cols.iter()
                    .map(|c| g.quote_ident(c))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let labels = label_clause(g, &e.alias, &e.labels)?;
            let mut s = format!(
                "    {}\n      SOURCE KEY ({}) REFERENCES {}\n      DESTINATION KEY ({}) REFERENCES {}",
                element_head(g, &e.alias, &e.table),
                list(&c.source.edge_columns),
                reference(g, src, &c.source.vertex_columns, &e.alias)?,
                list(&c.destination.edge_columns),
                reference(g, dst, &c.destination.vertex_columns, &e.alias)?,
            );
            if !labels.is_empty() {
                s.push_str("\n     ");
                s.push_str(&labels);
            }
            edges.push(s);
        }
        out.push_str(&edges.join(",\n"));
        out.push_str("\n  )");
    }
    Ok(out)
}
