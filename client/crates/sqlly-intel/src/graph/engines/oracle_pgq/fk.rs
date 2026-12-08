//! Draft a property graph from an Oracle schema's foreign keys (feature 7,
//! Oracle side). Pure: [`fk_catalog_queries`] says what to read from
//! `ALL_TABLES` / `ALL_TAB_COLUMNS` / `ALL_CONSTRAINTS` / `ALL_CONS_COLUMNS`,
//! [`parse_fk_catalog`] reads the rows, and [`draft_graph`] maps them:
//!
//! - every table with a primary key is a vertex table (key = the primary
//!   key, one label named after the table, every column a property);
//! - a table with exactly two foreign keys whose other columns are only its
//!   own key columns (a junction table) is an edge table between the two
//!   referenced tables, keyed by its primary key or else its foreign key
//!   columns, and is not also a vertex table;
//! - every other foreign key becomes an edge table over the referencing
//!   table itself (`ORDERS AS ORDERS_CUSTOMERS SOURCE KEY (ID) REFERENCES
//!   ORDERS (ID) DESTINATION KEY (CUSTOMER_ID) REFERENCES CUSTOMERS (ID)`),
//!   which Oracle accepts as a second element over the same table.
//!
//! The DDL is a draft: the UI shows it for review and never runs it on its
//! own.

use crate::graph::catalog::{CatalogQuery, CatalogResult, result_by_id};
use crate::graph::sqlgen::sql_literal;
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};
use sqlly_lang::sqlmodel::Dialect;

pub const FK_COLUMNS_QUERY_ID: &str = "oracle.fk.columns";
pub const FK_PKS_QUERY_ID: &str = "oracle.fk.pks";
pub const FK_FKS_QUERY_ID: &str = "oracle.fk.fks";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FkTable {
    pub owner: Option<String>,
    pub name: String,
    /// (column, data type) in column order.
    pub columns: Vec<(String, Option<String>)>,
    pub primary_key: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ForeignKey {
    pub table: String,
    pub name: String,
    pub columns: Vec<String>,
    pub ref_owner: Option<String>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FkCatalog {
    pub tables: Vec<FkTable>,
    pub foreign_keys: Vec<ForeignKey>,
}

fn owner_expr(owner: Option<&str>) -> String {
    match owner {
        Some(o) => sql_literal(Some(Dialect::Oracle), &serde_json::Value::String(o.into())),
        None => "SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA')".to_string(),
    }
}

/// Catalog queries for the tables of `owner` (current schema when `None`).
pub fn fk_catalog_queries(owner: Option<&str>) -> Vec<CatalogQuery> {
    let o = owner_expr(owner);
    vec![
        CatalogQuery::new(
            FK_COLUMNS_QUERY_ID,
            format!(
                "SELECT c.owner, c.table_name, c.column_name, c.data_type, c.column_id \
                 FROM all_tab_columns c \
                 JOIN all_tables t ON t.owner = c.owner AND t.table_name = c.table_name \
                 WHERE c.owner = {o} AND t.dropped = 'NO' AND t.nested = 'NO' \
                 AND t.secondary = 'N' AND (t.iot_type IS NULL OR t.iot_type = 'IOT') \
                 ORDER BY c.table_name, c.column_id"
            ),
        ),
        CatalogQuery::new(
            FK_PKS_QUERY_ID,
            format!(
                "SELECT c.table_name, cc.column_name, cc.position \
                 FROM all_constraints c \
                 JOIN all_cons_columns cc ON cc.owner = c.owner \
                 AND cc.constraint_name = c.constraint_name AND cc.table_name = c.table_name \
                 WHERE c.owner = {o} AND c.constraint_type = 'P' AND c.table_name NOT LIKE 'BIN$%' \
                 ORDER BY c.table_name, cc.position"
            ),
        ),
        CatalogQuery::new(
            FK_FKS_QUERY_ID,
            format!(
                "SELECT c.table_name, c.constraint_name, cc.column_name, cc.position, \
                 rc.owner AS r_owner, rc.table_name AS r_table_name, rc.column_name AS r_column_name \
                 FROM all_constraints c \
                 JOIN all_cons_columns cc ON cc.owner = c.owner \
                 AND cc.constraint_name = c.constraint_name AND cc.table_name = c.table_name \
                 JOIN all_cons_columns rc ON rc.owner = c.r_owner \
                 AND rc.constraint_name = c.r_constraint_name AND rc.position = cc.position \
                 WHERE c.owner = {o} AND c.constraint_type = 'R' AND c.table_name NOT LIKE 'BIN$%' \
                 ORDER BY c.table_name, c.constraint_name, cc.position"
            ),
        ),
    ]
}

pub fn parse_fk_catalog(results: &[CatalogResult<'_>]) -> FkCatalog {
    let mut cat = FkCatalog::default();
    if let Some(r) = result_by_id(results, FK_COLUMNS_QUERY_ID) {
        for row in r.rows {
            let (Some(table), Some(col)) = (r.text(row, "table_name"), r.text(row, "column_name"))
            else {
                continue;
            };
            let owner = r.text(row, "owner");
            let t = match cat.tables.iter().position(|t| t.name == table) {
                Some(i) => &mut cat.tables[i],
                None => {
                    cat.tables.push(FkTable {
                        owner,
                        name: table,
                        ..FkTable::default()
                    });
                    cat.tables.last_mut().expect("just pushed")
                }
            };
            t.columns.push((col, r.text(row, "data_type")));
        }
    }
    if let Some(r) = result_by_id(results, FK_PKS_QUERY_ID) {
        for row in r.rows {
            let (Some(table), Some(col)) = (r.text(row, "table_name"), r.text(row, "column_name"))
            else {
                continue;
            };
            if let Some(t) = cat.tables.iter_mut().find(|t| t.name == table) {
                t.primary_key.push(col);
            }
        }
    }
    if let Some(r) = result_by_id(results, FK_FKS_QUERY_ID) {
        for row in r.rows {
            let (Some(table), Some(name), Some(col), Some(rtable), Some(rcol)) = (
                r.text(row, "table_name"),
                r.text(row, "constraint_name"),
                r.text(row, "column_name"),
                r.text(row, "r_table_name"),
                r.text(row, "r_column_name"),
            ) else {
                continue;
            };
            match cat
                .foreign_keys
                .iter_mut()
                .find(|f| f.table == table && f.name == name)
            {
                Some(f) => {
                    f.columns.push(col);
                    f.ref_columns.push(rcol);
                }
                None => cat.foreign_keys.push(ForeignKey {
                    table,
                    name,
                    columns: vec![col],
                    ref_owner: r.text(row, "r_owner"),
                    ref_table: rtable,
                    ref_columns: vec![rcol],
                }),
            }
        }
    }
    cat
}

fn is_junction(t: &FkTable, fks: &[&ForeignKey]) -> bool {
    if fks.len() != 2 {
        return false;
    }
    t.columns.iter().all(|(c, _)| {
        fks.iter().any(|f| f.columns.iter().any(|x| name_eq(x, c)))
            || t.primary_key.iter().any(|k| name_eq(k, c))
    })
}

fn unique_alias(taken: &mut Vec<String>, wanted: &str) -> String {
    let mut alias = wanted.to_string();
    let mut n = 2;
    while taken.iter().any(|t| name_eq(t, &alias)) {
        alias = format!("{wanted}_{n}");
        n += 1;
    }
    taken.push(alias.clone());
    alias
}

/// Map `cat` to a draft graph named `name`. `tables`, when not empty,
/// limits the draft to those tables (foreign keys to tables outside it are
/// dropped).
pub fn draft_graph(
    cat: &FkCatalog,
    owner: Option<&str>,
    name: &str,
    tables: &[String],
) -> PropertyGraph {
    let in_scope = |t: &str| tables.is_empty() || tables.iter().any(|x| name_eq(x, t));
    let mut g = PropertyGraph::new(name);
    g.schema = owner.map(str::to_string);
    g.dialect = Some(GraphDialect::OraclePgq);
    let mut taken: Vec<String> = Vec::new();
    let props = |t: &FkTable, skip: &[&ForeignKey]| -> Vec<PropertyDef> {
        t.columns
            .iter()
            .filter(|(c, _)| !skip.iter().any(|f| f.columns.iter().any(|x| name_eq(x, c))))
            .map(|(c, ty)| PropertyDef {
                name: c.clone(),
                expression: None,
                data_type: ty.clone(),
            })
            .collect()
    };
    let table_ref = |t: &FkTable| TableRef::new(t.owner.as_deref().or(owner), &t.name);
    let fks_of = |t: &str| -> Vec<&ForeignKey> {
        cat.foreign_keys
            .iter()
            .filter(|f| name_eq(&f.table, t) && in_scope(&f.ref_table))
            .collect()
    };

    let mut junctions: Vec<&FkTable> = Vec::new();
    for t in cat.tables.iter().filter(|t| in_scope(&t.name)) {
        let fks = fks_of(&t.name);
        if is_junction(t, &fks) {
            junctions.push(t);
            continue;
        }
        if t.primary_key.is_empty() {
            continue;
        }
        g.vertex_tables.push(VertexTable {
            alias: unique_alias(&mut taken, &t.name),
            table: table_ref(t),
            key: t.primary_key.clone(),
            labels: vec![LabelDef {
                name: t.name.clone(),
                properties: props(t, &[]),
            }],
        });
    }
    let vertex_alias = |table: &str, g: &PropertyGraph| {
        g.vertex_tables
            .iter()
            .find(|v| name_eq(&v.table.name, table))
            .map(|v| v.alias.clone())
    };
    let endpoint = |vertex: String, fk: &ForeignKey| EdgeEndpoint {
        vertex,
        edge_columns: fk.columns.clone(),
        vertex_columns: fk.ref_columns.clone(),
    };

    let mut edges = Vec::new();
    for t in &junctions {
        let fks = fks_of(&t.name);
        let (Some(src), Some(dst)) = (
            vertex_alias(&fks[0].ref_table, &g),
            vertex_alias(&fks[1].ref_table, &g),
        ) else {
            continue;
        };
        let key = if t.primary_key.is_empty() {
            fks.iter().flat_map(|f| f.columns.clone()).collect()
        } else {
            t.primary_key.clone()
        };
        edges.push(EdgeTable {
            alias: unique_alias(&mut taken, &t.name),
            table: table_ref(t),
            key,
            connections: vec![EdgeConnection {
                source: endpoint(src, fks[0]),
                destination: endpoint(dst, fks[1]),
            }],
            labels: vec![LabelDef {
                name: t.name.clone(),
                properties: props(t, &fks),
            }],
        });
    }
    for v in g.vertex_tables.clone() {
        let Some(t) = cat.tables.iter().find(|t| name_eq(&t.name, &v.table.name)) else {
            continue;
        };
        for fk in fks_of(&t.name) {
            let Some(dst) = vertex_alias(&fk.ref_table, &g) else {
                continue;
            };
            let alias = unique_alias(&mut taken, &format!("{}_{}", t.name, fk.ref_table));
            edges.push(EdgeTable {
                alias: alias.clone(),
                table: v.table.clone(),
                key: v.key.clone(),
                connections: vec![EdgeConnection {
                    source: EdgeEndpoint {
                        vertex: v.alias.clone(),
                        edge_columns: v.key.clone(),
                        vertex_columns: v.key.clone(),
                    },
                    destination: endpoint(dst, fk),
                }],
                labels: vec![LabelDef {
                    name: alias,
                    properties: Vec::new(),
                }],
            });
        }
    }
    g.edge_tables = edges;
    g
}
