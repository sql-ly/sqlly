//! Oracle property graph catalog: the `ALL_PROPERTY_GRAPHS` / `ALL_PG_*`
//! dictionary views, verified against Oracle AI Database 26ai Free
//! (23.26.4). Column sets as found there:
//!
//! | View | Columns used |
//! |---|---|
//! | `ALL_PROPERTY_GRAPHS` | `OWNER, GRAPH_NAME, GRAPH_MODE` |
//! | `ALL_PG_ELEMENTS` | `OWNER, GRAPH_NAME, ELEMENT_NAME, ELEMENT_KIND` (`VERTEX`/`EDGE`), `OBJECT_OWNER, OBJECT_NAME` |
//! | `ALL_PG_ELEMENT_LABELS` | `OWNER, GRAPH_NAME, ELEMENT_NAME, LABEL_NAME` |
//! | `ALL_PG_LABEL_PROPERTIES` | `OWNER, GRAPH_NAME, LABEL_NAME, PROPERTY_NAME, DATA_TYPE, PROPERTY_ORDER` |
//! | `ALL_PG_PROP_DEFINITIONS` | `OWNER, GRAPH_NAME, ELEMENT_NAME, PROPERTY_NAME, COLUMN_NAME, COLUMN_EXPR` (`LONG`) |
//! | `ALL_PG_KEYS` | `OWNER, GRAPH_NAME, ELEMENT_NAME, COLUMN_NAME` |
//! | `ALL_PG_EDGE_RELATIONSHIPS` | `OWNER, GRAPH_NAME, EDGE_TAB_NAME, VERTEX_TAB_NAME, EDGE_END` (`SOURCE`/`DESTINATION`), `EDGE_COL_NAME, VERTEX_COL_NAME` |
//!
//! Neither `ALL_PG_KEYS` nor `ALL_PG_EDGE_RELATIONSHIPS` has a position
//! column, and an `ORDER BY` scrambles composite keys. Unsorted, both
//! return columns in definition order, so the queries number rows with
//! `ROWNUM` before sorting and the parser orders by that number.
//!
//! Labels are per graph, not per element: an element's label properties are
//! the label's `ALL_PG_LABEL_PROPERTIES` rows, and the element's own
//! `ALL_PG_PROP_DEFINITIONS` row says which column or expression backs each
//! one (`cname AS title` gives `COLUMN_NAME = CNAME`; `UPPER(nm) AS unm`
//! gives `COLUMN_EXPR = UPPER("NM")`).

use crate::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalogError, result_by_id};
use crate::graph::sqlgen::{ExistingIndex, sql_literal};
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};
use sqlly_lang::sqlmodel::Dialect;

pub const PROBE_QUERY_ID: &str = "oracle.probe";
pub const PRIVS_QUERY_ID: &str = "oracle.graph.privs";
pub const GRAPHS_QUERY_ID: &str = "oracle.graph.graphs";
pub const ELEMENTS_QUERY_ID: &str = "oracle.graph.elements";
pub const LABELS_QUERY_ID: &str = "oracle.graph.labels";
pub const LABEL_PROPS_QUERY_ID: &str = "oracle.graph.label_props";
pub const PROP_DEFS_QUERY_ID: &str = "oracle.graph.prop_defs";
pub const KEYS_QUERY_ID: &str = "oracle.graph.keys";
pub const EDGE_RELS_QUERY_ID: &str = "oracle.graph.edge_rels";
pub const INDEXES_QUERY_ID: &str = "oracle.graph.indexes";

/// The session's current schema, the default owner filter.
const CURRENT_SCHEMA: &str = "SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')";

/// Server version (`23.26.4.0.0` on 26ai; 23ai and 26ai both report 23).
pub fn probe_query() -> CatalogQuery {
    CatalogQuery::new(
        PROBE_QUERY_ID,
        "SELECT version_full AS server_version FROM product_component_version WHERE ROWNUM = 1",
    )
}

/// Whether the session may create property graphs (feature 7 drafts are
/// still shown without it, with the run action disabled).
pub fn privileges_query() -> CatalogQuery {
    CatalogQuery::new(
        PRIVS_QUERY_ID,
        "SELECT COUNT(*) AS can_create FROM session_privs \
         WHERE privilege IN ('CREATE PROPERTY GRAPH', 'CREATE ANY PROPERTY GRAPH')",
    )
}

/// What the probe found, beyond the version `resolve_graph_profile` reads.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OracleProbe {
    pub server_version: Option<String>,
    /// 23 for both 23ai and 26ai (`23.26.x`).
    pub major: Option<u32>,
    /// `CREATE [ANY] PROPERTY GRAPH` is granted to the session.
    pub can_create_graph: bool,
}

impl OracleProbe {
    /// SQL/PGQ (`CREATE PROPERTY GRAPH`, `GRAPH_TABLE`) arrived in 23ai.
    pub fn supports_sql_pgq(&self) -> bool {
        self.major.is_some_and(|m| m >= 23)
    }
}

pub fn parse_probe(results: &[CatalogResult<'_>]) -> OracleProbe {
    let server_version = result_by_id(results, PROBE_QUERY_ID)
        .and_then(|r| r.rows.first().and_then(|row| r.text(row, "server_version")));
    let major = server_version
        .as_deref()
        .and_then(sqlly_lang::graph::dialect::parse_major_version);
    let can_create_graph = result_by_id(results, PRIVS_QUERY_ID)
        .and_then(|r| r.rows.first().and_then(|row| r.text(row, "can_create")))
        .and_then(|t| t.trim().parse::<i64>().ok())
        .is_some_and(|n| n > 0);
    OracleProbe {
        server_version,
        major,
        can_create_graph,
    }
}

fn owner_filter(owner: Option<&str>) -> String {
    match owner {
        Some(o) => sql_literal(
            Some(Dialect::Oracle),
            &serde_json::Value::String(o.to_string()),
        ),
        None => CURRENT_SCHEMA.to_string(),
    }
}

/// The catalog queries for the graphs owned by `owner` (the session's
/// current schema when `None`).
pub fn list_graphs_queries_for_owner(owner: Option<&str>) -> Vec<CatalogQuery> {
    let o = owner_filter(owner);
    vec![
        CatalogQuery::new(
            GRAPHS_QUERY_ID,
            format!(
                "SELECT owner, graph_name, graph_mode FROM all_property_graphs \
                 WHERE owner = {o} ORDER BY graph_name"
            ),
        ),
        CatalogQuery::new(
            ELEMENTS_QUERY_ID,
            format!(
                "SELECT owner, graph_name, element_name, element_kind, object_owner, object_name \
                 FROM all_pg_elements WHERE owner = {o} \
                 ORDER BY graph_name, element_kind DESC, element_name"
            ),
        ),
        CatalogQuery::new(
            LABELS_QUERY_ID,
            format!(
                "SELECT owner, graph_name, element_name, label_name FROM all_pg_element_labels \
                 WHERE owner = {o} ORDER BY graph_name, element_name, label_name"
            ),
        ),
        CatalogQuery::new(
            LABEL_PROPS_QUERY_ID,
            format!(
                "SELECT owner, graph_name, label_name, property_name, data_type, property_order \
                 FROM all_pg_label_properties WHERE owner = {o} \
                 ORDER BY graph_name, label_name, property_order"
            ),
        ),
        CatalogQuery::new(
            PROP_DEFS_QUERY_ID,
            // COLUMN_EXPR is LONG: selected, never sorted on.
            format!(
                "SELECT owner, graph_name, element_name, property_name, column_name, column_expr \
                 FROM all_pg_prop_definitions WHERE owner = {o}"
            ),
        ),
        CatalogQuery::new(
            KEYS_QUERY_ID,
            format!(
                "SELECT * FROM (SELECT owner, graph_name, element_name, column_name, ROWNUM AS ord \
                 FROM all_pg_keys WHERE owner = {o}) ORDER BY graph_name, element_name, ord"
            ),
        ),
        CatalogQuery::new(
            EDGE_RELS_QUERY_ID,
            format!(
                "SELECT * FROM (SELECT owner, graph_name, edge_tab_name, vertex_tab_name, edge_end, \
                 edge_col_name, vertex_col_name, ROWNUM AS ord \
                 FROM all_pg_edge_relationships WHERE owner = {o}) \
                 ORDER BY graph_name, edge_tab_name, ord"
            ),
        ),
    ]
}

/// (property name, data type).
type TypedProperty = (String, Option<String>);

/// Rows of `id` sorted by the `ORD` column when present (stable).
fn rows_by_ord<'a>(r: &'a CatalogResult<'a>) -> Vec<&'a Vec<sqlly_core::event::CellValue>> {
    let mut rows: Vec<_> = r.rows.iter().collect();
    if r.column("ord").is_some() {
        rows.sort_by_key(|row| {
            r.text(row, "ord")
                .and_then(|t| t.trim().parse::<i64>().ok())
                .unwrap_or(i64::MAX)
        });
    }
    rows
}

/// Build [`PropertyGraph`]s from the [`list_graphs_queries_for_owner`]
/// results. Only the graphs and elements results are required; missing
/// label/property/key/relationship results leave those parts empty.
pub fn parse_graphs(
    results: &[CatalogResult<'_>],
) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
    let graphs_r = result_by_id(results, GRAPHS_QUERY_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(GRAPHS_QUERY_ID.to_string()))?;
    let elements_r = result_by_id(results, ELEMENTS_QUERY_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(ELEMENTS_QUERY_ID.to_string()))?;
    let mut graphs: Vec<PropertyGraph> = Vec::new();
    for row in graphs_r.rows {
        let Some(name) = graphs_r.text(row, "graph_name") else {
            continue;
        };
        let mut g = PropertyGraph::new(&name);
        g.schema = graphs_r.text(row, "owner");
        g.dialect = Some(GraphDialect::OraclePgq);
        graphs.push(g);
    }
    let find = |graphs: &[PropertyGraph], owner: Option<String>, name: &str| {
        graphs.iter().position(|g| {
            g.name == name
                && match (&g.schema, &owner) {
                    (Some(a), Some(b)) => a == b,
                    _ => true,
                }
        })
    };

    for row in elements_r.rows {
        let (Some(graph), Some(element), Some(kind), Some(object)) = (
            elements_r.text(row, "graph_name"),
            elements_r.text(row, "element_name"),
            elements_r.text(row, "element_kind"),
            elements_r.text(row, "object_name"),
        ) else {
            continue;
        };
        let owner = elements_r.text(row, "owner");
        let Some(gi) = find(&graphs, owner, &graph) else {
            continue;
        };
        let table = TableRef::new(elements_r.text(row, "object_owner").as_deref(), &object);
        let g = &mut graphs[gi];
        if kind.eq_ignore_ascii_case("EDGE") {
            g.edge_tables.push(EdgeTable {
                alias: element,
                table,
                key: Vec::new(),
                connections: Vec::new(),
                labels: Vec::new(),
            });
        } else {
            g.vertex_tables.push(VertexTable {
                alias: element,
                table,
                key: Vec::new(),
                labels: Vec::new(),
            });
        }
    }

    // Per graph: label -> [(property, data type)] in PROPERTY_ORDER.
    let mut label_props: Vec<(usize, String, Vec<TypedProperty>)> = Vec::new();
    if let Some(r) = result_by_id(results, LABEL_PROPS_QUERY_ID) {
        let mut rows: Vec<_> = r.rows.iter().collect();
        rows.sort_by_key(|row| {
            r.text(row, "property_order")
                .and_then(|t| t.trim().parse::<i64>().ok())
                .unwrap_or(i64::MAX)
        });
        for row in rows {
            let (Some(graph), Some(label), Some(prop)) = (
                r.text(row, "graph_name"),
                r.text(row, "label_name"),
                r.text(row, "property_name"),
            ) else {
                continue;
            };
            let Some(gi) = find(&graphs, r.text(row, "owner"), &graph) else {
                continue;
            };
            let data_type = r.text(row, "data_type");
            match label_props
                .iter_mut()
                .find(|(g, l, _)| *g == gi && *l == label)
            {
                Some((_, _, props)) => props.push((prop, data_type)),
                None => label_props.push((gi, label, vec![(prop, data_type)])),
            }
        }
    }

    // Per graph + element + property: the backing column or expression.
    let mut prop_defs: Vec<(usize, String, String, Option<String>)> = Vec::new();
    if let Some(r) = result_by_id(results, PROP_DEFS_QUERY_ID) {
        for row in r.rows {
            let (Some(graph), Some(element), Some(prop)) = (
                r.text(row, "graph_name"),
                r.text(row, "element_name"),
                r.text(row, "property_name"),
            ) else {
                continue;
            };
            let Some(gi) = find(&graphs, r.text(row, "owner"), &graph) else {
                continue;
            };
            let expression = match (r.text(row, "column_name"), r.text(row, "column_expr")) {
                (Some(col), _) if col == prop => None,
                (Some(col), _) => Some(oracle_ident(&col)),
                (None, Some(expr)) if !expr.trim().is_empty() => Some(expr.trim().to_string()),
                _ => None,
            };
            prop_defs.push((gi, element, prop, expression));
        }
    }

    if let Some(r) = result_by_id(results, LABELS_QUERY_ID) {
        for row in r.rows {
            let (Some(graph), Some(element), Some(label)) = (
                r.text(row, "graph_name"),
                r.text(row, "element_name"),
                r.text(row, "label_name"),
            ) else {
                continue;
            };
            let Some(gi) = find(&graphs, r.text(row, "owner"), &graph) else {
                continue;
            };
            let properties: Vec<PropertyDef> = label_props
                .iter()
                .find(|(g, l, _)| *g == gi && *l == label)
                .map(|(_, _, props)| {
                    props
                        .iter()
                        .map(|(name, data_type)| PropertyDef {
                            name: name.clone(),
                            expression: prop_defs
                                .iter()
                                .find(|(g, e, p, _)| *g == gi && *e == element && p == name)
                                .and_then(|(_, _, _, x)| x.clone()),
                            data_type: data_type.clone(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            let def = LabelDef {
                name: label,
                properties,
            };
            let g = &mut graphs[gi];
            if let Some(v) = g.vertex_tables.iter_mut().find(|v| v.alias == element) {
                v.labels.push(def);
            } else if let Some(e) = g.edge_tables.iter_mut().find(|e| e.alias == element) {
                e.labels.push(def);
            }
        }
    }

    if let Some(r) = result_by_id(results, KEYS_QUERY_ID) {
        for row in rows_by_ord(r) {
            let (Some(graph), Some(element), Some(col)) = (
                r.text(row, "graph_name"),
                r.text(row, "element_name"),
                r.text(row, "column_name"),
            ) else {
                continue;
            };
            let Some(gi) = find(&graphs, r.text(row, "owner"), &graph) else {
                continue;
            };
            let g = &mut graphs[gi];
            if let Some(v) = g.vertex_tables.iter_mut().find(|v| v.alias == element) {
                v.key.push(col);
            } else if let Some(e) = g.edge_tables.iter_mut().find(|e| e.alias == element) {
                e.key.push(col);
            }
        }
    }

    if let Some(r) = result_by_id(results, EDGE_RELS_QUERY_ID) {
        for row in rows_by_ord(r) {
            let (Some(graph), Some(edge), Some(vertex), Some(end), Some(ecol), Some(vcol)) = (
                r.text(row, "graph_name"),
                r.text(row, "edge_tab_name"),
                r.text(row, "vertex_tab_name"),
                r.text(row, "edge_end"),
                r.text(row, "edge_col_name"),
                r.text(row, "vertex_col_name"),
            ) else {
                continue;
            };
            let Some(gi) = find(&graphs, r.text(row, "owner"), &graph) else {
                continue;
            };
            let Some(e) = graphs[gi].edge_tables.iter_mut().find(|e| e.alias == edge) else {
                continue;
            };
            if e.connections.is_empty() {
                e.connections.push(EdgeConnection {
                    source: EdgeEndpoint::default(),
                    destination: EdgeEndpoint::default(),
                });
            }
            let c = &mut e.connections[0];
            let endpoint = if end.eq_ignore_ascii_case("SOURCE") {
                &mut c.source
            } else {
                &mut c.destination
            };
            endpoint.vertex = vertex;
            endpoint.edge_columns.push(ecol);
            endpoint.vertex_columns.push(vcol);
        }
    }

    Ok(graphs)
}

/// Unquoted when Oracle would read the name back unchanged, else quoted.
pub(super) fn oracle_ident(name: &str) -> String {
    crate::graph::sqlgen::quote_ident(Some(Dialect::Oracle), name)
}

/// Indexes on the tables behind `graph`'s edge (and vertex) elements, for
/// [`crate::graph::GraphSqlGen::index_advice`].
pub fn existing_indexes_query(graph: &PropertyGraph) -> CatalogQuery {
    let lit = |s: &str| sql_literal(Some(Dialect::Oracle), &serde_json::Value::String(s.into()));
    let mut tables: Vec<&TableRef> = graph
        .edge_tables
        .iter()
        .map(|e| &e.table)
        .chain(graph.vertex_tables.iter().map(|v| &v.table))
        .collect();
    tables.dedup_by(|a, b| a == b);
    let preds: Vec<String> = tables
        .iter()
        .map(|t| match &t.schema {
            Some(s) => format!(
                "(table_owner = {} AND table_name = {})",
                lit(s),
                lit(&t.name)
            ),
            None => format!(
                "(table_owner = {CURRENT_SCHEMA} AND table_name = {})",
                lit(&t.name)
            ),
        })
        .collect();
    let filter = if preds.is_empty() {
        "1 = 0".to_string()
    } else {
        preds.join(" OR ")
    };
    CatalogQuery::new(
        INDEXES_QUERY_ID,
        format!(
            "SELECT index_owner, index_name, table_owner, table_name, column_name, column_position \
             FROM all_ind_columns WHERE {filter} \
             ORDER BY table_owner, table_name, index_name, column_position"
        ),
    )
}

pub fn parse_existing_indexes(results: &[CatalogResult<'_>]) -> Vec<ExistingIndex> {
    let Some(r) = result_by_id(results, INDEXES_QUERY_ID) else {
        return Vec::new();
    };
    let mut out: Vec<(String, ExistingIndex)> = Vec::new();
    for row in r.rows {
        let (Some(owner), Some(table), Some(index), Some(col)) = (
            r.text(row, "table_owner"),
            r.text(row, "table_name"),
            r.text(row, "index_name"),
            r.text(row, "column_name"),
        ) else {
            continue;
        };
        let id = format!("{}.{index}", r.text(row, "index_owner").unwrap_or_default());
        match out.iter_mut().find(|(k, ix)| {
            *k == id && ix.table.name == table && ix.table.schema.as_deref() == Some(&owner)
        }) {
            Some((_, ix)) => ix.columns.push(col),
            None => out.push((
                id,
                ExistingIndex {
                    table: TableRef::new(Some(&owner), &table),
                    columns: vec![col],
                },
            )),
        }
    }
    out.into_iter().map(|(_, ix)| ix).collect()
}

/// True when `a` names the same table as `b`, treating a missing schema as
/// "any".
pub(super) fn same_table(a: &TableRef, b: &TableRef) -> bool {
    name_eq(&a.name, &b.name)
        && match (&a.schema, &b.schema) {
            (Some(x), Some(y)) => name_eq(x, y),
            _ => true,
        }
}
