//! SQL Server 2017+ graph tables. The database's `AS NODE` / `AS EDGE`
//! tables form one implicit graph: each node table is a vertex table
//! labelled with its own name, each edge table an edge table whose
//! `CONNECTION` constraint clauses become [`EdgeConnection`]s (none = any
//! node to any node). Endpoint references are the engine-managed
//! `$from_id` / `$to_id` pseudo-columns, so endpoint `edge_columns` are
//! empty and expand/stats/index advice are overridden here.

use crate::graph::catalog::{
    CatalogQuery, CatalogResult, GraphCatalog, GraphCatalogError, result_by_id,
};
use crate::graph::result::{ElementBinding, ElementKind, IdSource, LabelSource, ResultBindings};
use crate::graph::sqlgen::{
    ExistingIndex, ExpandDirection, ExpandRequest, GeneratedQuery, GraphGenError, GraphSqlGen,
    IndexAdvice, IndexReason, StatsKind, StatsQuery,
};
use crate::graph::target::GraphTarget;
use sqlly_lang::graph::{
    EdgeConnection, EdgeEndpoint, EdgeTable, GraphDialect, LabelDef, PropertyDef, PropertyGraph,
    TableRef, VertexTable, name_eq,
};

pub mod complete;
pub mod diagnostics;
pub mod fk_graph;
pub mod highlight;
pub mod indexes;
pub mod lex;
pub mod plan_hops;
pub mod resolve;
pub mod results;
pub mod schema_tree;
pub mod statement;

#[cfg(test)]
mod fixture;

pub struct SqlServerGraph;

pub const COLUMNS_QUERY_ID: &str = "tsql.graph.columns";
pub const CONNECTIONS_QUERY_ID: &str = "tsql.graph.connections";
/// Name of the implicit per-database graph.
pub const IMPLICIT_GRAPH_NAME: &str = "graph";

impl GraphCatalog for SqlServerGraph {
    fn probe_queries(&self) -> Vec<CatalogQuery> {
        vec![CatalogQuery::new(
            "tsql.probe",
            "SELECT CAST(SERVERPROPERTY('ProductVersion') AS nvarchar(128)) AS server_version, \
             CAST(SERVERPROPERTY('EngineEdition') AS int) AS engine_edition",
        )]
    }

    fn list_graphs_queries(&self) -> Vec<CatalogQuery> {
        vec![
            CatalogQuery::new(
                COLUMNS_QUERY_ID,
                "SELECT s.name AS schema_name, t.name AS table_name, t.is_node, t.is_edge, \
                 c.name AS column_name, c.column_id, COALESCE(ty.name, TYPE_NAME(c.system_type_id)) AS type_name, \
                 CAST(CASE WHEN c.graph_type IS NULL THEN 0 ELSE 1 END AS bit) AS is_graph_column, \
                 CAST(CASE WHEN ic.column_id IS NULL THEN 0 ELSE 1 END AS bit) AS is_pk \
                 FROM sys.tables t \
                 JOIN sys.schemas s ON s.schema_id = t.schema_id \
                 JOIN sys.columns c ON c.object_id = t.object_id \
                 LEFT JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
                 LEFT JOIN sys.indexes i ON i.object_id = t.object_id AND i.is_primary_key = 1 \
                 LEFT JOIN sys.index_columns ic ON ic.object_id = t.object_id AND ic.index_id = i.index_id AND ic.column_id = c.column_id \
                 WHERE t.is_node = 1 OR t.is_edge = 1 \
                 ORDER BY s.name, t.name, c.column_id",
            ),
            CatalogQuery::new(
                CONNECTIONS_QUERY_ID,
                "SELECT OBJECT_SCHEMA_NAME(ec.parent_object_id) AS edge_schema, \
                 OBJECT_NAME(ec.parent_object_id) AS edge_table, \
                 OBJECT_SCHEMA_NAME(ecc.from_object_id) AS from_schema, \
                 OBJECT_NAME(ecc.from_object_id) AS from_table, \
                 OBJECT_SCHEMA_NAME(ecc.to_object_id) AS to_schema, \
                 OBJECT_NAME(ecc.to_object_id) AS to_table \
                 FROM sys.edge_constraints ec \
                 JOIN sys.edge_constraint_clauses ecc ON ecc.object_id = ec.object_id \
                 ORDER BY 1, 2, 4, 6",
            ),
        ]
    }

    fn parse_graphs(
        &self,
        results: &[CatalogResult<'_>],
    ) -> Result<Vec<PropertyGraph>, GraphCatalogError> {
        let cols = result_by_id(results, COLUMNS_QUERY_ID)
            .ok_or_else(|| GraphCatalogError::MissingResult(COLUMNS_QUERY_ID.to_string()))?;
        let mut g = PropertyGraph::new(IMPLICIT_GRAPH_NAME);
        g.dialect = Some(GraphDialect::SqlServer);
        // Element alias: the table name, schema-qualified only when it is
        // not dbo (keeps the common case readable and unique).
        let alias_of = |schema: &str, table: &str| {
            if schema.eq_ignore_ascii_case("dbo") {
                table.to_string()
            } else {
                format!("{schema}.{table}")
            }
        };
        for row in cols.rows {
            let (Some(schema), Some(table), Some(column)) = (
                cols.text(row, "schema_name"),
                cols.text(row, "table_name"),
                cols.text(row, "column_name"),
            ) else {
                continue;
            };
            let alias = alias_of(&schema, &table);
            let is_node = cols.flag(row, "is_node");
            let is_graph_col = cols.flag(row, "is_graph_column") || column.starts_with('$');
            let is_pk = cols.flag(row, "is_pk");
            let prop = PropertyDef {
                name: column.clone(),
                expression: None,
                data_type: cols.text(row, "type_name"),
            };
            if is_node {
                if g.vertex(&alias).is_none() {
                    g.vertex_tables.push(VertexTable {
                        alias: alias.clone(),
                        table: TableRef::new(Some(&schema), &table),
                        key: Vec::new(),
                        labels: vec![LabelDef::new(&table, &[])],
                    });
                }
                let v = g
                    .vertex_tables
                    .iter_mut()
                    .find(|v| v.alias == alias)
                    .expect("inserted above");
                if !is_graph_col {
                    if is_pk {
                        v.key.push(column);
                    }
                    v.labels[0].properties.push(prop);
                }
            } else {
                if g.edge(&alias).is_none() {
                    g.edge_tables.push(EdgeTable {
                        alias: alias.clone(),
                        table: TableRef::new(Some(&schema), &table),
                        key: Vec::new(),
                        connections: Vec::new(),
                        labels: vec![LabelDef::new(&table, &[])],
                    });
                }
                let e = g
                    .edge_tables
                    .iter_mut()
                    .find(|e| e.alias == alias)
                    .expect("inserted above");
                if !is_graph_col {
                    e.labels[0].properties.push(prop);
                }
            }
        }
        if let Some(conns) = result_by_id(results, CONNECTIONS_QUERY_ID) {
            for row in conns.rows {
                let get = |n: &str| conns.text(row, n).unwrap_or_default();
                let edge_alias = alias_of(&get("edge_schema"), &get("edge_table"));
                let from = alias_of(&get("from_schema"), &get("from_table"));
                let to = alias_of(&get("to_schema"), &get("to_table"));
                if let Some(e) = g.edge_tables.iter_mut().find(|e| e.alias == edge_alias) {
                    let endpoint = |v: String| EdgeEndpoint {
                        vertex: v,
                        edge_columns: Vec::new(),
                        vertex_columns: Vec::new(),
                    };
                    e.connections.push(EdgeConnection {
                        source: endpoint(from),
                        destination: endpoint(to),
                    });
                }
            }
        }
        if g.vertex_tables.is_empty() && g.edge_tables.is_empty() {
            return Ok(Vec::new());
        }
        Ok(vec![g])
    }
}

impl GraphSqlGen for SqlServerGraph {
    fn target(&self) -> GraphTarget {
        GraphTarget::Native(GraphDialect::SqlServer)
    }

    /// `CREATE TABLE … AS NODE` / `AS EDGE` plus `CONNECTION` constraints.
    /// Untyped properties default to `nvarchar(4000)`.
    fn create_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        let mut out = Vec::new();
        let column_list = |labels: &[LabelDef], key: &[String]| {
            let mut cols: Vec<String> = Vec::new();
            let mut seen: Vec<&str> = Vec::new();
            for p in labels.iter().flat_map(|l| &l.properties) {
                if p.expression.is_some() || seen.iter().any(|s| name_eq(s, &p.name)) {
                    continue;
                }
                seen.push(&p.name);
                cols.push(format!(
                    "{} {}{}",
                    self.quote_ident(&p.name),
                    p.data_type.as_deref().unwrap_or("nvarchar(4000)"),
                    if key.iter().any(|k| name_eq(k, &p.name)) {
                        " NOT NULL"
                    } else {
                        ""
                    }
                ));
            }
            for k in key {
                if !seen.iter().any(|s| name_eq(s, k)) {
                    cols.push(format!("{} int NOT NULL", self.quote_ident(k)));
                }
            }
            if !key.is_empty() {
                cols.push(format!(
                    "PRIMARY KEY ({})",
                    key.iter()
                        .map(|k| self.quote_ident(k))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            cols
        };
        for v in &g.vertex_tables {
            let cols = column_list(&v.labels, &v.key);
            out.push(format!(
                "CREATE TABLE {} ({}) AS NODE;",
                self.table_name(&v.table),
                cols.join(", ")
            ));
        }
        for e in &g.edge_tables {
            let cols = column_list(&e.labels, &e.key);
            let body = if cols.is_empty() {
                String::new()
            } else {
                format!(" ({})", cols.join(", "))
            };
            out.push(format!(
                "CREATE TABLE {}{body} AS EDGE;",
                self.table_name(&e.table)
            ));
            if !e.connections.is_empty() {
                let mut clauses = Vec::new();
                for c in &e.connections {
                    let src = g
                        .vertex(&c.source.vertex)
                        .ok_or_else(|| GraphGenError::UnknownVertex(c.source.vertex.clone()))?;
                    let dst = g.vertex(&c.destination.vertex).ok_or_else(|| {
                        GraphGenError::UnknownVertex(c.destination.vertex.clone())
                    })?;
                    clauses.push(format!(
                        "{} TO {}",
                        self.table_name(&src.table),
                        self.table_name(&dst.table)
                    ));
                }
                out.push(format!(
                    "ALTER TABLE {} ADD CONSTRAINT {} CONNECTION ({});",
                    self.table_name(&e.table),
                    self.quote_ident(&format!("EC_{}", e.table.name)),
                    clauses.join(", ")
                ));
            }
        }
        Ok(out.join("\n"))
    }

    fn drop_graph_ddl(&self, g: &PropertyGraph) -> Result<String, GraphGenError> {
        let mut out: Vec<String> = g
            .edge_tables
            .iter()
            .map(|e| format!("DROP TABLE IF EXISTS {};", self.table_name(&e.table)))
            .collect();
        out.extend(
            g.vertex_tables
                .iter()
                .map(|v| format!("DROP TABLE IF EXISTS {};", self.table_name(&v.table))),
        );
        Ok(out.join("\n"))
    }

    /// One `MATCH` query per edge table that can touch the vertex table.
    fn expand_queries(
        &self,
        g: &PropertyGraph,
        req: &ExpandRequest,
    ) -> Result<Vec<GeneratedQuery>, GraphGenError> {
        let start = g
            .vertex(&req.vertex_table)
            .ok_or_else(|| GraphGenError::UnknownVertex(req.vertex_table.clone()))?;
        if !by_graph_id(req) && (start.key.is_empty() || req.key.len() != start.key.len()) {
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
            // Neighbour tables reachable over this edge in the asked direction.
            let mut targets: Vec<(&VertexTable, bool)> = Vec::new();
            let mut push = |v: &'_ str, outgoing: bool| {
                if let Some(t) = g.vertex(v)
                    && !targets
                        .iter()
                        .any(|(x, o)| x.alias == t.alias && *o == outgoing)
                {
                    targets.push((t, outgoing));
                }
            };
            if e.is_unconstrained() {
                for v in &g.vertex_tables {
                    if req.direction != ExpandDirection::Incoming {
                        push(&v.alias, true);
                    }
                    if req.direction != ExpandDirection::Outgoing {
                        push(&v.alias, false);
                    }
                }
            } else {
                for c in &e.connections {
                    if req.direction != ExpandDirection::Incoming
                        && name_eq(&c.source.vertex, &start.alias)
                    {
                        push(&c.destination.vertex, true);
                    }
                    if req.direction != ExpandDirection::Outgoing
                        && name_eq(&c.destination.vertex, &start.alias)
                    {
                        push(&c.source.vertex, false);
                    }
                }
            }
            for (other, outgoing) in targets {
                out.push(self.expand_one(start, e, other, outgoing, req));
            }
        }
        Ok(out)
    }

    fn stats_queries(&self, g: &PropertyGraph) -> Vec<StatsQuery> {
        let mut out = Vec::new();
        for v in &g.vertex_tables {
            out.push(StatsQuery {
                kind: StatsKind::VertexCount {
                    vertex_table: v.alias.clone(),
                },
                sql: format!(
                    "SELECT COUNT(*) AS vertices FROM {}",
                    self.table_name(&v.table)
                ),
            });
        }
        for v in &g.vertex_tables {
            // Nodes no edge table references on either side.
            let touching: Vec<String> = g
                .edge_tables
                .iter()
                .filter(|e| {
                    e.is_unconstrained()
                        || e.connections.iter().any(|c| {
                            name_eq(&c.source.vertex, &v.alias)
                                || name_eq(&c.destination.vertex, &v.alias)
                        })
                })
                .map(|e| {
                    let t = self.table_name(&e.table);
                    format!(
                        "NOT EXISTS (SELECT 1 FROM {t} x WHERE x.$from_id = v.$node_id) AND NOT EXISTS (SELECT 1 FROM {t} x WHERE x.$to_id = v.$node_id)"
                    )
                })
                .collect();
            let filter = if touching.is_empty() {
                String::new()
            } else {
                format!(" WHERE {}", touching.join(" AND "))
            };
            out.push(StatsQuery {
                kind: StatsKind::OrphanCount {
                    vertex_table: v.alias.clone(),
                },
                sql: format!(
                    "SELECT COUNT(*) AS orphans FROM {} v{filter}",
                    self.table_name(&v.table)
                ),
            });
        }
        for e in &g.edge_tables {
            let t = self.table_name(&e.table);
            out.push(StatsQuery {
                kind: StatsKind::EdgeCount {
                    edge_table: e.alias.clone(),
                },
                sql: format!("SELECT COUNT(*) AS edges FROM {t}"),
            });
            out.push(StatsQuery {
                kind: StatsKind::OutDegreeDistribution {
                    edge_table: e.alias.clone(),
                },
                sql: format!(
                    "SELECT d.degree, COUNT(*) AS vertices FROM (SELECT $from_id AS from_id, COUNT(*) AS degree FROM {t} GROUP BY $from_id) d GROUP BY d.degree ORDER BY d.degree"
                ),
            });
            out.push(StatsQuery {
                kind: StatsKind::TopHubs {
                    edge_table: e.alias.clone(),
                },
                sql: format!(
                    "SELECT TOP (10) $from_id AS from_id, COUNT(*) AS degree FROM {t} GROUP BY $from_id ORDER BY COUNT(*) DESC"
                ),
            });
        }
        out
    }

    /// Microsoft's guidance: index `($from_id, $to_id)` and `($to_id,
    /// $from_id)` on edge tables.
    fn index_advice(&self, g: &PropertyGraph, existing: &[ExistingIndex]) -> Vec<IndexAdvice> {
        let mut out = Vec::new();
        for e in &g.edge_tables {
            for (cols, reason, suffix) in [
                (["$from_id", "$to_id"], IndexReason::EdgeSource, "from_to"),
                (
                    ["$to_id", "$from_id"],
                    IndexReason::EdgeDestination,
                    "to_from",
                ),
            ] {
                let covered = existing.iter().any(|ix| {
                    name_eq(&ix.table.name, &e.table.name)
                        && ix
                            .columns
                            .first()
                            .is_some_and(|c| indexes::graph_column(c) == Some(cols[0]))
                });
                if covered {
                    continue;
                }
                out.push(IndexAdvice {
                    table: e.table.clone(),
                    columns: cols.iter().map(|c| c.to_string()).collect(),
                    reason,
                    ddl: format!(
                        "CREATE INDEX {} ON {} ({}, {})",
                        self.quote_ident(&format!("ix_{}_{suffix}", e.table.name)),
                        self.table_name(&e.table),
                        cols[0],
                        cols[1]
                    ),
                });
            }
        }
        out
    }
}

/// An expand request that names the start node by graph id (`["#12"]`,
/// from a `$node_id`) rather than by primary key.
fn by_graph_id(req: &ExpandRequest) -> bool {
    matches!(req.key.as_slice(), [serde_json::Value::String(k)] if k.starts_with('#') && k[1..].parse::<i64>().is_ok())
}

impl SqlServerGraph {
    fn expand_one(
        &self,
        start: &VertexTable,
        e: &EdgeTable,
        other: &VertexTable,
        outgoing: bool,
        req: &ExpandRequest,
    ) -> GeneratedQuery {
        let q = |s: &str| self.quote_ident(s);
        let mut select =
            vec!["CONCAT(N'#', GRAPH_ID_FROM_EDGE_ID(e.$edge_id)) AS e__edge_id".to_string()];
        let mut edge_props = Vec::new();
        for p in e.labels.iter().flat_map(|l| &l.properties) {
            select.push(format!(
                "e.{} AS {}",
                q(&p.name),
                q(&format!("e__{}", p.name))
            ));
            edge_props.push((p.name.clone(), format!("e__{}", p.name)));
        }
        let mut node_props = Vec::new();
        let mut node_cols: Vec<&str> = other.key.iter().map(String::as_str).collect();
        for p in other.labels.iter().flat_map(|l| &l.properties) {
            if !node_cols.iter().any(|c| name_eq(c, &p.name)) {
                node_cols.push(&p.name);
            }
        }
        for c in &node_cols {
            select.push(format!("n.{} AS {}", q(c), q(&format!("n__{c}"))));
            node_props.push((c.to_string(), format!("n__{c}")));
        }
        // Tables without a primary key are identified by graph id.
        let node_id_cols: Vec<String> = if other.key.is_empty() {
            select.push("CONCAT(N'#', GRAPH_ID_FROM_NODE_ID(n.$node_id)) AS n__gid".to_string());
            vec!["n__gid".to_string()]
        } else {
            other.key.iter().map(|k| format!("n__{k}")).collect()
        };
        let arrow = if outgoing { "s-(e)->n" } else { "s<-(e)-n" };
        let filter: Vec<String> = if by_graph_id(req) {
            let gid = req.key[0]
                .as_str()
                .and_then(|k| k.strip_prefix('#'))
                .and_then(|k| k.parse::<i64>().ok())
                .unwrap_or(-1);
            vec![format!(
                "s.$node_id = NODE_ID_FROM_PARTS(OBJECT_ID(N'{}'), {gid})",
                self.table_name(&start.table).replace('\'', "''")
            )]
        } else {
            start
                .key
                .iter()
                .zip(&req.key)
                .map(|(k, v)| format!("s.{} = {}", q(k), self.literal(v)))
                .collect()
        };
        let sql = format!(
            "SELECT TOP ({}) {} FROM {} AS s, {} AS e, {} AS n WHERE MATCH({arrow}) AND {}",
            req.limit.max(1),
            select.join(", "),
            self.table_name(&start.table),
            self.table_name(&e.table),
            self.table_name(&other.table),
            filter.join(" AND ")
        );
        let label = |l: &[LabelDef]| {
            l.first()
                .map_or(LabelSource::None, |l| LabelSource::Fixed(l.name.clone()))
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
                        variable: "start".into(),
                        kind: ElementKind::Node,
                        scope: start.alias.clone(),
                        id: IdSource::Constant(req.key.clone()),
                        label: label(&start.labels),
                        properties: Vec::new(),
                        endpoints: None,
                    },
                    ElementBinding {
                        variable: "n".into(),
                        kind: ElementKind::Node,
                        scope: other.alias.clone(),
                        id: IdSource::Columns(node_id_cols),
                        label: label(&other.labels),
                        properties: node_props,
                        endpoints: None,
                    },
                    ElementBinding {
                        variable: "e".into(),
                        kind: ElementKind::Edge,
                        scope: e.alias.clone(),
                        id: IdSource::Columns(vec!["e__edge_id".into()]),
                        label: label(&e.labels),
                        properties: edge_props,
                        endpoints: Some((src.into(), dst.into())),
                    },
                ],
                json_columns: Vec::new(),
                path_columns: Vec::new(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::event::{CellValue, ResultColumn};

    fn col(n: &str) -> ResultColumn {
        ResultColumn {
            name: n.into(),
            data_type: String::new(),
            nullable: true,
        }
    }

    fn catalog() -> PropertyGraph {
        let s = |v: &str| CellValue::String(v.into());
        let b = CellValue::Bool;
        let columns: Vec<ResultColumn> = [
            "schema_name",
            "table_name",
            "is_node",
            "is_edge",
            "column_name",
            "column_id",
            "type_name",
            "is_graph_column",
            "is_pk",
        ]
        .iter()
        .map(|n| col(n))
        .collect();
        let row = |t: &str, node: bool, c: &str, ty: &str, graph: bool, pk: bool| {
            vec![
                s("dbo"),
                s(t),
                b(node),
                b(!node),
                s(c),
                CellValue::I64(1),
                s(ty),
                b(graph),
                b(pk),
            ]
        };
        let rows = vec![
            row("Person", true, "$node_id_ABC", "nvarchar", true, false),
            row("Person", true, "id", "int", false, true),
            row("Person", true, "name", "nvarchar", false, false),
            row("City", true, "id", "int", false, true),
            row("livesIn", false, "$edge_id_X", "nvarchar", true, false),
            row("livesIn", false, "since", "int", false, false),
        ];
        let ccols: Vec<ResultColumn> = [
            "edge_schema",
            "edge_table",
            "from_schema",
            "from_table",
            "to_schema",
            "to_table",
        ]
        .iter()
        .map(|n| col(n))
        .collect();
        let crow = vec![vec![
            s("dbo"),
            s("livesIn"),
            s("dbo"),
            s("Person"),
            s("dbo"),
            s("City"),
        ]];
        let mut graphs = SqlServerGraph
            .parse_graphs(&[
                CatalogResult {
                    id: COLUMNS_QUERY_ID,
                    columns: &columns,
                    rows: &rows,
                },
                CatalogResult {
                    id: CONNECTIONS_QUERY_ID,
                    columns: &ccols,
                    rows: &crow,
                },
            ])
            .unwrap();
        graphs.remove(0)
    }

    #[test]
    fn parses_node_and_edge_tables() {
        let g = catalog();
        assert_eq!(g.vertex_labels(), vec!["Person", "City"]);
        assert_eq!(g.vertex("Person").unwrap().key, vec!["id"]);
        let props: Vec<_> = g
            .properties_of_label("Person")
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(props, vec!["id", "name"], "graph columns are hidden");
        assert_eq!(
            g.edge_labels_between(Some("Person"), Some("City")),
            vec!["livesIn"]
        );
        assert!(g.validate().is_empty(), "{:?}", g.validate());
    }

    #[test]
    fn expand_uses_match() {
        let g = catalog();
        let q = SqlServerGraph
            .expand_queries(
                &g,
                &ExpandRequest {
                    vertex_table: "Person".into(),
                    key: vec![serde_json::Value::from(7)],
                    direction: ExpandDirection::Outgoing,
                    edge_labels: vec![],
                    limit: 50,
                },
            )
            .unwrap();
        assert_eq!(q.len(), 1);
        assert_eq!(
            q[0].sql,
            "SELECT TOP (50) CONCAT(N'#', GRAPH_ID_FROM_EDGE_ID(e.$edge_id)) AS e__edge_id, e.since AS e__since, n.id AS n__id FROM dbo.Person AS s, dbo.livesIn AS e, dbo.City AS n WHERE MATCH(s-(e)->n) AND s.id = 7"
        );
    }

    #[test]
    fn ddl_and_index_advice() {
        let g = catalog();
        let ddl = SqlServerGraph.create_graph_ddl(&g).unwrap();
        assert!(ddl.contains("CREATE TABLE dbo.Person (id int NOT NULL, name nvarchar, PRIMARY KEY (id)) AS NODE;"), "{ddl}");
        assert!(ddl.contains("CONNECTION (dbo.Person TO dbo.City)"), "{ddl}");
        let advice = SqlServerGraph.index_advice(&g, &[]);
        assert_eq!(advice.len(), 2);
        assert_eq!(
            advice[0].ddl,
            "CREATE INDEX ix_livesIn_from_to ON dbo.livesIn ($from_id, $to_id)"
        );
    }
}
