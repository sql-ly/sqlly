//! DuckPGQ graphs from `__duckpgq_internal` (feature 6 on DuckDB).
//!
//! DuckPGQ keeps one row per element table and graph, with these columns in
//! duckpgq `7e300af593` (older builds have a prefix of them; everything is
//! read by name and optional):
//!
//! `property_graph, table_name, label, is_vertex_table, source_table,
//! source_pk[], source_fk[], destination_table, destination_pk[],
//! destination_fk[], discriminator, sub_labels[], catalog, schema,
//! source_catalog, source_schema, destination_catalog, destination_schema,
//! properties[], column_aliases[], graph_catalog, graph_schema, verified`
//!
//! Observed behaviour this parser follows:
//! - Element aliases (`person AS p`) are not stored; `table_name` is the
//!   table, so the element alias is the table name.
//! - `properties` are the queryable names. `column_aliases` records
//!   `PROPERTIES (name AS full_name)` but `a.full_name` fails to bind while
//!   `a.name` works, so aliases are ignored.
//! - `schema` is `''` for unqualified tables.
//! - Keys are not stored for vertex tables; the vertex key is the table's
//!   primary key, else the columns edges reference (`*_pk`).
//!
//! Column types and primary keys come from `duckdb_columns()` and
//! `duckdb_constraints()`, restricted to the tables the graphs use.

use super::session::GRAPH_CATALOG_TABLE;
use crate::graph::catalog::{
    CatalogQuery, CatalogResult, GraphCatalogError, cell_text, result_by_id,
};
use sqlly_core::event::CellValue;
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};

pub const GRAPHS_ID: &str = "duckpgq.graphs";
pub const COLUMNS_ID: &str = "duckpgq.columns";
pub const KEYS_ID: &str = "duckpgq.keys";

pub fn list_graphs_queries() -> Vec<CatalogQuery> {
    vec![
        CatalogQuery::new(GRAPHS_ID, format!("SELECT * FROM {GRAPH_CATALOG_TABLE}")),
        CatalogQuery::new(
            COLUMNS_ID,
            format!(
                "SELECT schema_name, table_name, column_name, data_type, column_index \
                 FROM duckdb_columns() \
                 WHERE database_name = current_database() \
                 AND table_name IN (SELECT table_name FROM {GRAPH_CATALOG_TABLE}) \
                 ORDER BY schema_name, table_name, column_index"
            ),
        ),
        CatalogQuery::new(
            KEYS_ID,
            format!(
                "SELECT schema_name, table_name, constraint_column_names \
                 FROM duckdb_constraints() \
                 WHERE constraint_type = 'PRIMARY KEY' \
                 AND database_name = current_database() \
                 AND table_name IN (SELECT table_name FROM {GRAPH_CATALOG_TABLE})"
            ),
        ),
    ]
}

/// A `VARCHAR[]` cell: JSON text (`["a","b"]`, how the DuckDB driver
/// renders lists) or DuckDB's own text form (`[a, b]`).
pub fn list_cell(cell: Option<&CellValue>) -> Vec<String> {
    let Some(text) = cell.and_then(cell_text) else {
        return Vec::new();
    };
    let t = text.trim();
    if let Ok(serde_json::Value::Array(items)) = serde_json::from_str::<serde_json::Value>(t) {
        return items
            .iter()
            .filter_map(|v| match v {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Null => None,
                other => Some(other.to_string()),
            })
            .collect();
    }
    let Some(inner) = t.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return if t.is_empty() {
            Vec::new()
        } else {
            vec![t.to_string()]
        };
    };
    inner
        .split(',')
        .map(|s| s.trim().trim_matches('\'').trim_matches('"').to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn list_col(r: &CatalogResult<'_>, row: &[CellValue], name: &str) -> Vec<String> {
    list_cell(r.column(name).and_then(|i| row.get(i)))
}

fn schema_of(text: Option<String>) -> Option<String> {
    text.filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("main"))
}

struct Element {
    graph: String,
    graph_schema: Option<String>,
    table: TableRef,
    label: String,
    sub_labels: Vec<String>,
    is_vertex: bool,
    source: Option<(String, Vec<String>, Vec<String>)>,
    destination: Option<(String, Vec<String>, Vec<String>)>,
    properties: Vec<String>,
}

pub fn parse_graphs(
    results: &[CatalogResult<'_>],
) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
    // No catalog table yet (or the caller skipped the queries): no graphs.
    let Some(g) = result_by_id(results, GRAPHS_ID) else {
        return Ok(Vec::new());
    };
    for required in ["property_graph", "table_name", "is_vertex_table"] {
        if g.column(required).is_none() {
            return Err(GraphCatalogError::Malformed(format!(
                "{GRAPHS_ID} has no `{required}` column"
            )));
        }
    }
    let columns = result_by_id(results, COLUMNS_ID);
    let keys = result_by_id(results, KEYS_ID);
    let column_type = |table: &TableRef, column: &str| -> Option<String> {
        let c = columns?;
        c.rows.iter().find_map(|row| {
            let t = c.text(row, "table_name")?;
            let s = schema_of(c.text(row, "schema_name"));
            let col = c.text(row, "column_name")?;
            (name_eq(&t, &table.name)
                && (table.schema.is_none()
                    || s.as_deref()
                        .zip(table.schema.as_deref())
                        .is_some_and(|(a, b)| name_eq(a, b)))
                && name_eq(&col, column))
            .then(|| c.text(row, "data_type"))
            .flatten()
        })
    };
    let table_columns = |table: &TableRef| -> Vec<String> {
        let Some(c) = columns else {
            return Vec::new();
        };
        c.rows
            .iter()
            .filter(|row| {
                c.text(row, "table_name")
                    .is_some_and(|t| name_eq(&t, &table.name))
                    && (table.schema.is_none()
                        || schema_of(c.text(row, "schema_name"))
                            .as_deref()
                            .zip(table.schema.as_deref())
                            .is_some_and(|(a, b)| name_eq(a, b)))
            })
            .filter_map(|row| c.text(row, "column_name"))
            .collect()
    };
    let primary_key = |table: &TableRef| -> Vec<String> {
        let Some(k) = keys else {
            return Vec::new();
        };
        k.rows
            .iter()
            .find(|row| {
                k.text(row, "table_name")
                    .is_some_and(|t| name_eq(&t, &table.name))
                    && (table.schema.is_none()
                        || schema_of(k.text(row, "schema_name"))
                            .as_deref()
                            .zip(table.schema.as_deref())
                            .is_some_and(|(a, b)| name_eq(a, b)))
            })
            .map(|row| list_col(k, row, "constraint_column_names"))
            .unwrap_or_default()
    };

    let mut elements = Vec::new();
    for row in g.rows {
        let (Some(graph), Some(table_name)) =
            (g.text(row, "property_graph"), g.text(row, "table_name"))
        else {
            continue;
        };
        let is_vertex = g.flag(row, "is_vertex_table");
        let endpoint = |table_col: &str, pk: &str, fk: &str| {
            g.text(row, table_col)
                .map(|t| (t, list_col(g, row, pk), list_col(g, row, fk)))
        };
        let table = TableRef {
            schema: schema_of(g.text(row, "schema")),
            name: table_name.clone(),
        };
        elements.push(Element {
            graph,
            graph_schema: schema_of(g.text(row, "graph_schema")),
            label: g.text(row, "label").unwrap_or_else(|| table_name.clone()),
            sub_labels: list_col(g, row, "sub_labels"),
            source: (!is_vertex)
                .then(|| endpoint("source_table", "source_pk", "source_fk"))
                .flatten(),
            destination: (!is_vertex)
                .then(|| endpoint("destination_table", "destination_pk", "destination_fk"))
                .flatten(),
            properties: list_col(g, row, "properties"),
            table,
            is_vertex,
        });
    }

    let mut graphs: Vec<PropertyGraph> = Vec::new();
    for el in &elements {
        let idx = match graphs.iter().position(|pg| name_eq(&pg.name, &el.graph)) {
            Some(i) => i,
            None => {
                graphs.push(PropertyGraph {
                    schema: el.graph_schema.clone(),
                    name: el.graph.clone(),
                    dialect: Some(GraphDialect::DuckPgq),
                    vertex_tables: Vec::new(),
                    edge_tables: Vec::new(),
                });
                graphs.len() - 1
            }
        };
        // `properties` is empty for NO PROPERTIES; a missing column (older
        // duckpgq) means every column.
        let names: Vec<String> = if g.column("properties").is_some() {
            el.properties.clone()
        } else {
            table_columns(&el.table)
        };
        let props: Vec<PropertyDef> = names
            .iter()
            .map(|n| PropertyDef {
                name: n.clone(),
                expression: None,
                data_type: column_type(&el.table, n),
            })
            .collect();
        let mut labels = vec![LabelDef {
            name: el.label.clone(),
            properties: props.clone(),
        }];
        for sub in &el.sub_labels {
            if !labels.iter().any(|l| name_eq(&l.name, sub)) {
                labels.push(LabelDef {
                    name: sub.clone(),
                    properties: props.clone(),
                });
            }
        }
        let graph = &mut graphs[idx];
        if el.is_vertex {
            let mut key = primary_key(&el.table);
            if key.is_empty() {
                // The columns edges reference on this table.
                key = elements
                    .iter()
                    .filter(|e| !e.is_vertex && name_eq(&e.graph, &el.graph))
                    .flat_map(|e| [&e.source, &e.destination])
                    .flatten()
                    .find(|(t, pk, _)| name_eq(t, &el.table.name) && !pk.is_empty())
                    .map(|(_, pk, _)| pk.clone())
                    .unwrap_or_default();
            }
            graph.vertex_tables.push(VertexTable {
                alias: el.table.name.clone(),
                table: el.table.clone(),
                key,
                labels,
            });
        } else {
            let endpoint = |e: &Option<(String, Vec<String>, Vec<String>)>| {
                e.as_ref().map(|(t, pk, fk)| EdgeEndpoint {
                    vertex: t.clone(),
                    edge_columns: fk.clone(),
                    vertex_columns: pk.clone(),
                })
            };
            let connections = match (endpoint(&el.source), endpoint(&el.destination)) {
                (Some(source), Some(destination)) => vec![EdgeConnection {
                    source,
                    destination,
                }],
                _ => Vec::new(),
            };
            graph.edge_tables.push(EdgeTable {
                alias: el.table.name.clone(),
                table: el.table.clone(),
                key: primary_key(&el.table),
                connections,
                labels,
            });
        }
    }
    Ok(graphs)
}
