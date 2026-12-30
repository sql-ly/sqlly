//! Generate SQL Server graph tables from foreign keys (feature 7, the SQL
//! Server half: the generic inference that produces a SQL/PGQ `CREATE
//! PROPERTY GRAPH` lives in `graph::fk_generate`).
//!
//! SQL Server has no property-graph view over existing tables: a graph is
//! made of real `AS NODE` / `AS EDGE` tables. So the draft here is a
//! migration script the user reviews before running:
//!
//! 1. every table with a primary key becomes a node table (same columns,
//!    same key) in a target schema (default `graph`), filled by
//!    `INSERT … SELECT` from the original;
//! 2. every foreign key becomes an edge table `{Child}_{Parent}` from the
//!    child node to the parent node, with a `CONNECTION` constraint, filled by
//!    joining the original child rows to both new node tables;
//! 3. a junction table (its primary key is exactly two foreign keys) becomes
//!    one edge table between the two tables it links, keeping its other
//!    columns as edge properties;
//! 4. `($from_id, $to_id)` / `($to_id, $from_id)` indexes on every edge
//!    table, from the edge index advisor.
//!
//! Nothing is executed; tables without a primary key are reported and
//! skipped.

use super::SqlServerGraph;
use crate::graph::catalog::{CatalogQuery, CatalogResult, result_by_id};
use crate::graph::sqlgen::GraphSqlGen;
use serde::Serialize;
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};

pub const REL_COLUMNS_QUERY_ID: &str = "tsql.fkgraph.columns";
pub const REL_FKS_QUERY_ID: &str = "tsql.fkgraph.fks";

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelColumn {
    pub name: String,
    /// Full T-SQL type, e.g. `nvarchar(100)`, `decimal(10, 2)`.
    pub data_type: String,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelForeignKey {
    pub name: String,
    pub columns: Vec<String>,
    pub references: TableRef,
    pub ref_columns: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RelTable {
    pub table: TableRef,
    pub columns: Vec<RelColumn>,
    pub primary_key: Vec<String>,
    pub foreign_keys: Vec<RelForeignKey>,
}

/// Catalog queries for the ordinary (non-graph) user tables, their columns
/// with full types, primary keys and foreign keys.
pub fn relational_schema_queries() -> Vec<CatalogQuery> {
    vec![
        CatalogQuery::new(
            REL_COLUMNS_QUERY_ID,
            "SELECT s.name AS schema_name, t.name AS table_name, c.name AS column_name, c.column_id, \
             CASE WHEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) IN ('varchar','char','varbinary','binary') THEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) + '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length AS varchar(10)) END + ')' \
                  WHEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) IN ('nvarchar','nchar') THEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) + '(' + CASE WHEN c.max_length = -1 THEN 'max' ELSE CAST(c.max_length / 2 AS varchar(10)) END + ')' \
                  WHEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) IN ('decimal','numeric') THEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) + '(' + CAST(c.precision AS varchar(10)) + ', ' + CAST(c.scale AS varchar(10)) + ')' \
                  WHEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) IN ('datetime2','time','datetimeoffset') THEN COALESCE(ty.name, TYPE_NAME(c.system_type_id)) + '(' + CAST(c.scale AS varchar(10)) + ')' \
                  ELSE COALESCE(ty.name, TYPE_NAME(c.system_type_id)) END AS type_text, \
             c.is_nullable, \
             CAST(CASE WHEN ic.column_id IS NULL THEN 0 ELSE 1 END AS bit) AS is_pk, ic.key_ordinal AS pk_ordinal \
             FROM sys.tables t \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN sys.columns c ON c.object_id = t.object_id \
             LEFT JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
             LEFT JOIN sys.indexes i ON i.object_id = t.object_id AND i.is_primary_key = 1 \
             LEFT JOIN sys.index_columns ic ON ic.object_id = t.object_id AND ic.index_id = i.index_id AND ic.column_id = c.column_id \
             WHERE t.is_node = 0 AND t.is_edge = 0 AND t.is_ms_shipped = 0 AND c.is_computed = 0 \
             ORDER BY s.name, t.name, c.column_id",
        ),
        CatalogQuery::new(
            REL_FKS_QUERY_ID,
            "SELECT fk.name AS fk_name, OBJECT_SCHEMA_NAME(fk.parent_object_id) AS schema_name, \
             OBJECT_NAME(fk.parent_object_id) AS table_name, pc.name AS column_name, \
             OBJECT_SCHEMA_NAME(fk.referenced_object_id) AS ref_schema, OBJECT_NAME(fk.referenced_object_id) AS ref_table, \
             rc.name AS ref_column, fkc.constraint_column_id \
             FROM sys.foreign_keys fk \
             JOIN sys.foreign_key_columns fkc ON fkc.constraint_object_id = fk.object_id \
             JOIN sys.columns pc ON pc.object_id = fkc.parent_object_id AND pc.column_id = fkc.parent_column_id \
             JOIN sys.columns rc ON rc.object_id = fkc.referenced_object_id AND rc.column_id = fkc.referenced_column_id \
             JOIN sys.tables pt ON pt.object_id = fk.parent_object_id \
             WHERE pt.is_node = 0 AND pt.is_edge = 0 \
             ORDER BY 2, 3, 1, fkc.constraint_column_id",
        ),
    ]
}

pub fn parse_relational_schema(results: &[CatalogResult<'_>]) -> Vec<RelTable> {
    let mut out: Vec<RelTable> = Vec::new();
    if let Some(cols) = result_by_id(results, REL_COLUMNS_QUERY_ID) {
        let mut pk: Vec<(TableRef, i64, String)> = Vec::new();
        for row in cols.rows {
            let (Some(schema), Some(table), Some(column)) = (
                cols.text(row, "schema_name"),
                cols.text(row, "table_name"),
                cols.text(row, "column_name"),
            ) else {
                continue;
            };
            let t = TableRef::new(Some(&schema), &table);
            if out.last().is_none_or(|x| x.table != t) {
                out.push(RelTable {
                    table: t.clone(),
                    columns: Vec::new(),
                    primary_key: Vec::new(),
                    foreign_keys: Vec::new(),
                });
            }
            let rt = out.last_mut().expect("pushed");
            rt.columns.push(RelColumn {
                name: column.clone(),
                data_type: cols
                    .text(row, "type_text")
                    .unwrap_or_else(|| "nvarchar(4000)".into()),
                nullable: cols.flag(row, "is_nullable"),
            });
            if cols.flag(row, "is_pk") {
                let ord = cols
                    .text(row, "pk_ordinal")
                    .and_then(|o| o.parse().ok())
                    .unwrap_or(0);
                pk.push((t, ord, column));
            }
        }
        pk.sort_by(|a, b| a.0.display().cmp(&b.0.display()).then(a.1.cmp(&b.1)));
        for (t, _, c) in pk {
            if let Some(rt) = out.iter_mut().find(|x| x.table == t) {
                rt.primary_key.push(c);
            }
        }
    }
    if let Some(fks) = result_by_id(results, REL_FKS_QUERY_ID) {
        for row in fks.rows {
            let get = |n: &str| fks.text(row, n).unwrap_or_default();
            let t = TableRef::new(Some(&get("schema_name")), &get("table_name"));
            let Some(rt) = out.iter_mut().find(|x| x.table == t) else {
                continue;
            };
            let name = get("fk_name");
            if rt.foreign_keys.last().is_none_or(|f| f.name != name) {
                rt.foreign_keys.push(RelForeignKey {
                    name: name.clone(),
                    columns: Vec::new(),
                    references: TableRef::new(Some(&get("ref_schema")), &get("ref_table")),
                    ref_columns: Vec::new(),
                });
            }
            let fk = rt.foreign_keys.last_mut().expect("pushed");
            fk.columns.push(get("column_name"));
            fk.ref_columns.push(get("ref_column"));
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FkGraphOptions {
    /// Schema the node and edge tables are created in (must differ from the
    /// source tables' schema or the names collide).
    pub target_schema: String,
    /// Emit `INSERT … SELECT` statements that copy the data.
    pub copy_data: bool,
    /// Emit the advised `$from_id` / `$to_id` indexes.
    pub indexes: bool,
}

impl Default for FkGraphOptions {
    fn default() -> Self {
        Self {
            target_schema: "graph".into(),
            copy_data: true,
            indexes: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum FkGraphWarning {
    /// No primary key: rows can't be matched to edges.
    NoPrimaryKey(TableRef),
    /// The foreign key points at a table that is not in the input or has no
    /// primary key.
    DanglingForeignKey { table: TableRef, fk: String },
    /// Foreign key columns don't reference the whole primary key.
    PartialKeyReference { table: TableRef, fk: String },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct FkGraphDraft {
    pub graph: PropertyGraph,
    /// The reviewed-before-running T-SQL script.
    pub script: String,
    pub warnings: Vec<FkGraphWarning>,
    /// Source table each node/edge table is filled from.
    pub sources: Vec<(TableRef, TableRef)>,
}

fn is_junction(t: &RelTable) -> bool {
    if t.foreign_keys.len() != 2 || t.primary_key.is_empty() {
        return false;
    }
    let mut fk_cols: Vec<&str> = t
        .foreign_keys
        .iter()
        .flat_map(|f| f.columns.iter().map(String::as_str))
        .collect();
    fk_cols.sort_by_key(|c| c.to_ascii_lowercase());
    fk_cols.dedup_by(|a, b| name_eq(a, b));
    let mut pk: Vec<&str> = t.primary_key.iter().map(String::as_str).collect();
    pk.sort_by_key(|c| c.to_ascii_lowercase());
    pk.len() == fk_cols.len() && pk.iter().zip(&fk_cols).all(|(a, b)| name_eq(a, b))
}

/// Build the draft graph and migration script.
pub fn draft_graph_from_fks(tables: &[RelTable], opts: &FkGraphOptions) -> FkGraphDraft {
    let sqlgen_ = SqlServerGraph;
    let q = |s: &str| sqlgen_.quote_ident(s);
    let target = |name: &str| TableRef::new(Some(&opts.target_schema), name);
    let mut warnings = Vec::new();
    let mut g = PropertyGraph::new(super::IMPLICIT_GRAPH_NAME);
    g.dialect = Some(GraphDialect::SqlServer);
    let mut sources: Vec<(TableRef, TableRef)> = Vec::new();
    let props = |cols: &[&RelColumn]| -> Vec<PropertyDef> {
        cols.iter()
            .map(|c| PropertyDef {
                name: c.name.clone(),
                expression: None,
                data_type: Some(c.data_type.clone()),
            })
            .collect()
    };
    let node_tables: Vec<&RelTable> = tables.iter().filter(|t| !is_junction(t)).collect();
    for t in &node_tables {
        if t.primary_key.is_empty() {
            warnings.push(FkGraphWarning::NoPrimaryKey(t.table.clone()));
            continue;
        }
        let cols: Vec<&RelColumn> = t.columns.iter().collect();
        g.vertex_tables.push(VertexTable {
            alias: t.table.name.clone(),
            table: target(&t.table.name),
            key: t.primary_key.clone(),
            labels: vec![LabelDef {
                name: t.table.name.clone(),
                properties: props(&cols),
            }],
        });
        sources.push((target(&t.table.name), t.table.clone()));
    }
    let node_of = |r: &TableRef, g: &PropertyGraph| -> Option<String> {
        tables
            .iter()
            .find(|t| t.table == *r || (name_eq(&t.table.name, &r.name) && r.schema.is_none()))
            .filter(|t| !t.primary_key.is_empty() && !is_junction(t))
            .and_then(|t| g.vertex(&t.table.name).map(|v| v.alias.clone()))
    };
    // (edge alias, source table, how to fill it)
    struct Fill {
        edge: String,
        from_node: String,
        to_node: String,
        source: TableRef,
        from_cols: Vec<(String, String)>,
        to_cols: Vec<(String, String)>,
        props: Vec<String>,
    }
    let mut fills: Vec<Fill> = Vec::new();
    let mut used_names: Vec<String> = g.vertex_tables.iter().map(|v| v.alias.clone()).collect();
    let unique = |base: String, used: &mut Vec<String>| {
        let mut name = base.clone();
        let mut n = 2;
        while used.iter().any(|u| name_eq(u, &name)) {
            name = format!("{base}{n}");
            n += 1;
        }
        used.push(name.clone());
        name
    };
    for t in tables {
        if is_junction(t) {
            let (a, b) = (&t.foreign_keys[0], &t.foreign_keys[1]);
            let (Some(from), Some(to)) = (node_of(&a.references, &g), node_of(&b.references, &g))
            else {
                warnings.push(FkGraphWarning::DanglingForeignKey {
                    table: t.table.clone(),
                    fk: a.name.clone(),
                });
                continue;
            };
            let extra: Vec<&RelColumn> = t
                .columns
                .iter()
                .filter(|c| {
                    !t.foreign_keys
                        .iter()
                        .any(|f| f.columns.iter().any(|x| name_eq(x, &c.name)))
                })
                .collect();
            let name = unique(t.table.name.clone(), &mut used_names);
            push_edge(&mut g, &name, target(&name), &from, &to, props(&extra));
            sources.push((target(&name), t.table.clone()));
            fills.push(Fill {
                edge: name,
                from_node: from,
                to_node: to,
                source: t.table.clone(),
                from_cols: a
                    .columns
                    .iter()
                    .cloned()
                    .zip(a.ref_columns.iter().cloned())
                    .collect(),
                to_cols: b
                    .columns
                    .iter()
                    .cloned()
                    .zip(b.ref_columns.iter().cloned())
                    .collect(),
                props: extra.iter().map(|c| c.name.clone()).collect(),
            });
            continue;
        }
        let Some(from) = g.vertex(&t.table.name).map(|v| v.alias.clone()) else {
            continue;
        };
        for fk in &t.foreign_keys {
            let Some(to) = node_of(&fk.references, &g) else {
                warnings.push(FkGraphWarning::DanglingForeignKey {
                    table: t.table.clone(),
                    fk: fk.name.clone(),
                });
                continue;
            };
            let to_key = &g.vertex(&to).expect("node").key;
            if to_key.len() != fk.ref_columns.len()
                || !to_key
                    .iter()
                    .all(|k| fk.ref_columns.iter().any(|r| name_eq(r, k)))
            {
                warnings.push(FkGraphWarning::PartialKeyReference {
                    table: t.table.clone(),
                    fk: fk.name.clone(),
                });
                continue;
            }
            let name = unique(
                format!("{}_{}", t.table.name, fk.references.name),
                &mut used_names,
            );
            push_edge(&mut g, &name, target(&name), &from, &to, Vec::new());
            sources.push((target(&name), t.table.clone()));
            let from_key = g.vertex(&from).expect("node").key.clone();
            fills.push(Fill {
                edge: name,
                from_node: from.clone(),
                to_node: to,
                source: t.table.clone(),
                from_cols: from_key.iter().map(|k| (k.clone(), k.clone())).collect(),
                to_cols: fk
                    .columns
                    .iter()
                    .cloned()
                    .zip(fk.ref_columns.iter().cloned())
                    .collect(),
                props: Vec::new(),
            });
        }
    }

    // Script.
    let mut s = String::new();
    s.push_str("-- Draft generated by SQLly from foreign keys. Review before running.\n");
    s.push_str(&format!(
        "IF SCHEMA_ID(N'{0}') IS NULL EXEC(N'CREATE SCHEMA {1}');\nGO\n",
        opts.target_schema.replace('\'', "''"),
        q(&opts.target_schema).replace('\'', "''")
    ));
    if let Ok(ddl) = sqlgen_.create_graph_ddl(&g) {
        s.push_str(&ddl);
        s.push('\n');
    }
    if opts.copy_data && (!g.vertex_tables.is_empty()) {
        s.push_str("GO\n-- Copy the data.\n");
        for v in &g.vertex_tables {
            let Some((_, src)) = sources.iter().find(|(t, _)| *t == v.table) else {
                continue;
            };
            let cols: Vec<String> = v.labels[0].properties.iter().map(|p| q(&p.name)).collect();
            s.push_str(&format!(
                "INSERT INTO {} ({}) SELECT {} FROM {};\n",
                sqlgen_.table_name(&v.table),
                cols.join(", "),
                cols.join(", "),
                sqlgen_.table_name(src)
            ));
        }
        for f in &fills {
            let (Some(e), Some(fv), Some(tv)) = (
                g.edge(&f.edge),
                g.vertex(&f.from_node),
                g.vertex(&f.to_node),
            ) else {
                continue;
            };
            let mut cols = vec!["$from_id".to_string(), "$to_id".to_string()];
            let mut sel = vec!["f.$node_id".to_string(), "t.$node_id".to_string()];
            for p in &f.props {
                cols.push(q(p));
                sel.push(format!("s.{}", q(p)));
            }
            let on = |alias: &str, pairs: &[(String, String)]| {
                pairs
                    .iter()
                    .map(|(src_col, node_col)| {
                        format!("{alias}.{} = s.{}", q(node_col), q(src_col))
                    })
                    .collect::<Vec<_>>()
                    .join(" AND ")
            };
            s.push_str(&format!(
                "INSERT INTO {} ({}) SELECT {} FROM {} AS s JOIN {} AS f ON {} JOIN {} AS t ON {};\n",
                sqlgen_.table_name(&e.table),
                cols.join(", "),
                sel.join(", "),
                sqlgen_.table_name(&f.source),
                sqlgen_.table_name(&fv.table),
                on("f", &f.from_cols),
                sqlgen_.table_name(&tv.table),
                on("t", &f.to_cols),
            ));
        }
    }
    if opts.indexes {
        let advice = sqlgen_.index_advice(&g, &[]);
        if !advice.is_empty() {
            s.push_str("GO\n-- Edge indexes (feature 19 advice).\n");
            for a in advice {
                s.push_str(&a.ddl);
                s.push_str(";\n");
            }
        }
    }
    FkGraphDraft {
        graph: g,
        script: s,
        warnings,
        sources,
    }
}

fn push_edge(
    g: &mut PropertyGraph,
    alias: &str,
    table: TableRef,
    from: &str,
    to: &str,
    properties: Vec<PropertyDef>,
) {
    let ep = |v: &str| EdgeEndpoint {
        vertex: v.to_string(),
        edge_columns: Vec::new(),
        vertex_columns: Vec::new(),
    };
    g.edge_tables.push(EdgeTable {
        alias: alias.to_string(),
        table,
        key: Vec::new(),
        connections: vec![EdgeConnection {
            source: ep(from),
            destination: ep(to),
        }],
        labels: vec![LabelDef {
            name: alias.to_string(),
            properties,
        }],
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::engines::sqlserver::fixture::{cols, s};
    use sqlly_core::event::CellValue;

    /// The relational half of `sqlserver_social.sql`, as the catalog
    /// queries return it.
    fn shop() -> Vec<RelTable> {
        let ccols = cols(&[
            "schema_name",
            "table_name",
            "column_name",
            "column_id",
            "type_text",
            "is_nullable",
            "is_pk",
            "pk_ordinal",
        ]);
        let r = |t: &str, c: &str, ty: &str, null: bool, pk: Option<i64>| {
            vec![
                s("dbo"),
                s(t),
                s(c),
                CellValue::I64(1),
                s(ty),
                CellValue::Bool(null),
                CellValue::Bool(pk.is_some()),
                pk.map_or(CellValue::Null, CellValue::I64),
            ]
        };
        let crows = vec![
            r("Customer", "CustomerId", "int", false, Some(1)),
            r("Customer", "Name", "nvarchar(100)", false, None),
            r("OrderLine", "OrderId", "int", false, Some(1)),
            r("OrderLine", "ProductId", "int", false, Some(2)),
            r("OrderLine", "Quantity", "int", false, None),
            r("Orders", "OrderId", "int", false, Some(1)),
            r("Orders", "CustomerId", "int", false, None),
            r("Orders", "OrderedAt", "datetime2(7)", true, None),
            r("Product", "ProductId", "int", false, Some(1)),
            r("Product", "Title", "nvarchar(100)", false, None),
            r("Product", "Price", "decimal(10, 2)", true, None),
            r("AuditLog", "Message", "nvarchar(max)", true, None),
        ];
        let fcols = cols(&[
            "fk_name",
            "schema_name",
            "table_name",
            "column_name",
            "ref_schema",
            "ref_table",
            "ref_column",
            "constraint_column_id",
        ]);
        let f = |n: &str, t: &str, c: &str, rt: &str, rc: &str| {
            vec![
                s(n),
                s("dbo"),
                s(t),
                s(c),
                s("dbo"),
                s(rt),
                s(rc),
                CellValue::I64(1),
            ]
        };
        let frows = vec![
            f(
                "FK_OrderLine_Orders",
                "OrderLine",
                "OrderId",
                "Orders",
                "OrderId",
            ),
            f(
                "FK_OrderLine_Product",
                "OrderLine",
                "ProductId",
                "Product",
                "ProductId",
            ),
            f(
                "FK_Orders_Customer",
                "Orders",
                "CustomerId",
                "Customer",
                "CustomerId",
            ),
        ];
        parse_relational_schema(&[
            CatalogResult {
                id: REL_COLUMNS_QUERY_ID,
                columns: &ccols,
                rows: &crows,
            },
            CatalogResult {
                id: REL_FKS_QUERY_ID,
                columns: &fcols,
                rows: &frows,
            },
        ])
    }

    #[test]
    fn parses_tables_keys_and_fks() {
        let t = shop();
        assert_eq!(t.len(), 5);
        let ol = t.iter().find(|t| t.table.name == "OrderLine").unwrap();
        assert_eq!(ol.primary_key, vec!["OrderId", "ProductId"]);
        assert_eq!(ol.foreign_keys.len(), 2);
        assert!(is_junction(ol));
        assert!(!is_junction(
            t.iter().find(|t| t.table.name == "Orders").unwrap()
        ));
    }

    #[test]
    fn draft_has_nodes_fk_edges_and_junction_edges() {
        let d = draft_graph_from_fks(&shop(), &FkGraphOptions::default());
        assert_eq!(
            d.graph.vertex_labels(),
            vec!["Customer", "Orders", "Product"]
        );
        assert_eq!(d.graph.edge_labels(), vec!["OrderLine", "Orders_Customer"]);
        assert_eq!(
            d.warnings,
            vec![FkGraphWarning::NoPrimaryKey(TableRef::new(
                Some("dbo"),
                "AuditLog"
            ))]
        );
        assert_eq!(
            d.graph.edge_labels_between(Some("Orders"), Some("Product")),
            vec!["OrderLine"]
        );
        assert!(d.graph.validate().is_empty(), "{:?}", d.graph.validate());
        let script = &d.script;
        for want in [
            "IF SCHEMA_ID(N'graph') IS NULL EXEC(N'CREATE SCHEMA graph');",
            "CREATE TABLE graph.Customer (CustomerId int NOT NULL, Name nvarchar(100), PRIMARY KEY (CustomerId)) AS NODE;",
            "CREATE TABLE graph.Product (ProductId int NOT NULL, Title nvarchar(100), Price decimal(10, 2), PRIMARY KEY (ProductId)) AS NODE;",
            "CREATE TABLE graph.OrderLine (Quantity int) AS EDGE;",
            "ALTER TABLE graph.OrderLine ADD CONSTRAINT EC_OrderLine CONNECTION (graph.Orders TO graph.Product);",
            "CREATE TABLE graph.Orders_Customer AS EDGE;",
            "INSERT INTO graph.Customer (CustomerId, Name) SELECT CustomerId, Name FROM dbo.Customer;",
            "INSERT INTO graph.OrderLine ($from_id, $to_id, Quantity) SELECT f.$node_id, t.$node_id, s.Quantity FROM dbo.OrderLine AS s JOIN graph.Orders AS f ON f.OrderId = s.OrderId JOIN graph.Product AS t ON t.ProductId = s.ProductId;",
            "INSERT INTO graph.Orders_Customer ($from_id, $to_id) SELECT f.$node_id, t.$node_id FROM dbo.Orders AS s JOIN graph.Orders AS f ON f.OrderId = s.OrderId JOIN graph.Customer AS t ON t.CustomerId = s.CustomerId;",
            "CREATE INDEX ix_Orders_Customer_from_to ON graph.Orders_Customer ($from_id, $to_id);",
        ] {
            assert!(script.contains(want), "missing\n{want}\nin\n{script}");
        }
    }

    #[test]
    fn script_passes_our_own_graph_diagnostics() {
        let d = draft_graph_from_fks(&shop(), &FkGraphOptions::default());
        let diags = super::super::diagnostics::diagnostics(&d.script, None);
        assert!(diags.is_empty(), "{diags:?}");
    }

    #[test]
    fn name_collisions_get_suffixes() {
        let mut t = shop();
        // A second FK from Orders to Customer.
        let o = t.iter_mut().find(|t| t.table.name == "Orders").unwrap();
        o.columns.push(RelColumn {
            name: "ReferrerId".into(),
            data_type: "int".into(),
            nullable: true,
        });
        o.foreign_keys.push(RelForeignKey {
            name: "FK_Orders_Referrer".into(),
            columns: vec!["ReferrerId".into()],
            references: TableRef::new(Some("dbo"), "Customer"),
            ref_columns: vec!["CustomerId".into()],
        });
        let d = draft_graph_from_fks(&t, &FkGraphOptions::default());
        assert!(
            d.graph.edge("Orders_Customer2").is_some(),
            "{:?}",
            d.graph.edge_labels()
        );
    }
}
