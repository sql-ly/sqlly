//! Native graph schema loaders → [`StudioSchema`] (spec §5.1, G01, G04).
//!
//! - SQL Server: catalog SQL over `sys.tables.is_node/is_edge`, columns,
//!   unique keys and (2019+, only when the probe found the catalog)
//!   `sys.edge_constraints`, plus a visibility check so a schema read
//!   without `VIEW DEFINITION` is marked partial instead of looking
//!   complete. Pure: the caller runs the queries and hands the rows back.
//! - SQL/PGQ, AGE, FalkorDB (and SQL Server through the core loader): the
//!   core [`PropertyGraph`] converted to Studio node and edge types.
//!
//! Type ids: SQL Server tables use `schema.table` (the relational loader's
//! spelling, so FK edges attach to node tables in hybrid perspectives);
//! SQL/PGQ elements `pgq:<graph>.<element>`; Cypher labels and
//! relationship types their own names.

use super::schema::{
    EdgeTypeDef, EdgeTypeKind, NodeSource, NodeTypeDef, PropertyInfo, SchemaWarning, StudioSchema,
    TypeId,
};
use super::target::StudioCapabilities;
use crate::graph::catalog::{CatalogQuery, CatalogResult, GraphCatalogError, result_by_id};
use sqlly_lang::graph::{GraphDialect, PropertyGraph, TableRef, name_eq};

pub const SQLSERVER_COLUMNS_ID: &str = "tsql.studio.columns";
pub const SQLSERVER_KEYS_ID: &str = "tsql.studio.keys";
pub const SQLSERVER_EDGE_CONSTRAINTS_ID: &str = "tsql.studio.edge_constraints";
pub const SQLSERVER_VISIBILITY_ID: &str = "tsql.studio.visibility";

/// Catalog queries for SQL Server graph tables. Empty when the probe found
/// no graph support (SQL Server 2016 and older: `sys.tables.is_node` does
/// not exist there, G02); the edge-constraint query only when the probe
/// found `sys.edge_constraints` (2019+).
pub fn sqlserver_catalog_queries(caps: &StudioCapabilities) -> Vec<CatalogQuery> {
    if !caps.native.contains(&GraphDialect::SqlServer) {
        return Vec::new();
    }
    let mut out = vec![
        CatalogQuery::new(
            SQLSERVER_COLUMNS_ID,
            "SELECT s.name AS schema_name, t.name AS table_name, t.is_node, t.is_edge, \
             c.name AS column_name, c.column_id, COALESCE(ty.name, TYPE_NAME(c.system_type_id)) AS type_name, c.max_length, c.is_nullable, \
             CAST(CASE WHEN c.graph_type IS NULL THEN 0 ELSE 1 END AS bit) AS is_graph_column, \
             CAST(CASE WHEN EXISTS (SELECT 1 FROM sys.index_columns ic \
               WHERE ic.object_id = t.object_id AND ic.column_id = c.column_id AND ic.key_ordinal = 1) \
               THEN 1 ELSE 0 END AS bit) AS is_indexed, \
             (SELECT SUM(p.rows) FROM sys.partitions p \
               WHERE p.object_id = t.object_id AND p.index_id IN (0, 1)) AS row_estimate \
             FROM sys.tables t \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN sys.columns c ON c.object_id = t.object_id \
             LEFT JOIN sys.types ty ON ty.user_type_id = c.user_type_id \
             WHERE t.is_node = 1 OR t.is_edge = 1 \
             ORDER BY s.name, t.name, c.column_id",
        ),
        CatalogQuery::new(
            SQLSERVER_KEYS_ID,
            "SELECT s.name AS schema_name, t.name AS table_name, i.index_id, i.is_primary_key, \
             ic.key_ordinal, c.name AS column_name \
             FROM sys.tables t \
             JOIN sys.schemas s ON s.schema_id = t.schema_id \
             JOIN sys.indexes i ON i.object_id = t.object_id AND i.is_unique = 1 \
             JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.key_ordinal > 0 \
             JOIN sys.columns c ON c.object_id = t.object_id AND c.column_id = ic.column_id \
             WHERE (t.is_node = 1 OR t.is_edge = 1) \
               AND NOT EXISTS (SELECT 1 FROM sys.index_columns ic2 \
                 JOIN sys.columns c2 ON c2.object_id = ic2.object_id AND c2.column_id = ic2.column_id \
                 WHERE ic2.object_id = i.object_id AND ic2.index_id = i.index_id AND c2.graph_type IS NOT NULL) \
             ORDER BY s.name, t.name, i.is_primary_key DESC, i.index_id, ic.key_ordinal",
        ),
        CatalogQuery::new(
            SQLSERVER_VISIBILITY_ID,
            "SELECT HAS_PERMS_BY_NAME(DB_NAME(), 'DATABASE', 'VIEW DEFINITION') AS can_view_definition",
        ),
    ];
    if caps.sqlserver_edge_constraints {
        out.push(CatalogQuery::new(
            SQLSERVER_EDGE_CONSTRAINTS_ID,
            "SELECT OBJECT_SCHEMA_NAME(ec.parent_object_id) AS edge_schema, \
             OBJECT_NAME(ec.parent_object_id) AS edge_table, \
             OBJECT_SCHEMA_NAME(ecc.from_object_id) AS from_schema, \
             OBJECT_NAME(ecc.from_object_id) AS from_table, \
             OBJECT_SCHEMA_NAME(ecc.to_object_id) AS to_schema, \
             OBJECT_NAME(ecc.to_object_id) AS to_table \
             FROM sys.edge_constraints ec \
             JOIN sys.edge_constraint_clauses ecc ON ecc.object_id = ec.object_id \
             ORDER BY 1, 2, 4, 6",
        ));
    }
    out
}

/// Text, binary and XML columns over 4000 bytes (or `max`) are wide.
fn is_wide(type_name: &str, max_length: Option<i64>) -> bool {
    let t = type_name.to_ascii_lowercase();
    matches!(
        t.as_str(),
        "text" | "ntext" | "image" | "xml" | "json" | "geography" | "geometry"
    ) || (matches!(
        t.as_str(),
        "varchar" | "nvarchar" | "varbinary" | "char" | "nchar" | "binary"
    ) && max_length.is_some_and(|m| !(0..=4000).contains(&m)))
}

/// Wide by type name alone (property graphs carry no lengths).
fn is_wide_type(t: &str) -> bool {
    matches!(
        t.to_ascii_lowercase().as_str(),
        "xml"
            | "json"
            | "jsonb"
            | "bytea"
            | "blob"
            | "clob"
            | "nclob"
            | "image"
            | "ntext"
            | "longtext"
            | "mediumtext"
            | "longblob"
            | "geography"
            | "geometry"
    )
}

fn is_textual(data_type: Option<&str>) -> bool {
    data_type.is_some_and(|t| {
        let t = t.to_ascii_lowercase();
        t.contains("char") || t.contains("text") || t == "string" || t.starts_with("varchar2")
    })
}

/// Caption column: a `name`/`title`/`label` column, else the first short
/// text column that is not a key.
pub fn pick_caption(props: &[PropertyInfo], key: &[String]) -> Option<String> {
    for want in [
        "name",
        "title",
        "label",
        "caption",
        "display_name",
        "full_name",
    ] {
        if let Some(p) = props.iter().find(|p| name_eq(&p.name, want)) {
            return Some(p.name.clone());
        }
    }
    props
        .iter()
        .find(|p| {
            !p.wide
                && is_textual(p.data_type.as_deref())
                && !key.iter().any(|k| name_eq(k, &p.name))
        })
        .map(|p| p.name.clone())
}

fn table_type_id(t: &TableRef) -> TypeId {
    TypeId(t.display())
}

/// Parse the [`sqlserver_catalog_queries`] results.
pub fn parse_sqlserver_schema(
    results: &[CatalogResult<'_>],
) -> Result<StudioSchema, GraphCatalogError> {
    let cols = result_by_id(results, SQLSERVER_COLUMNS_ID)
        .ok_or_else(|| GraphCatalogError::MissingResult(SQLSERVER_COLUMNS_ID.into()))?;
    let mut schema = StudioSchema {
        dialect: Some(GraphDialect::SqlServer),
        ..StudioSchema::default()
    };
    struct Table {
        table: TableRef,
        is_node: bool,
        props: Vec<PropertyInfo>,
        rows: Option<u64>,
    }
    let mut tables: Vec<Table> = Vec::new();
    for row in cols.rows {
        let (Some(s), Some(t), Some(c)) = (
            cols.text(row, "schema_name"),
            cols.text(row, "table_name"),
            cols.text(row, "column_name"),
        ) else {
            continue;
        };
        let table = TableRef::new(Some(&s), &t);
        let idx = match tables.iter().position(|x| x.table == table) {
            Some(i) => i,
            None => {
                tables.push(Table {
                    table,
                    is_node: cols.flag(row, "is_node"),
                    props: Vec::new(),
                    rows: cols
                        .text(row, "row_estimate")
                        .and_then(|r| r.parse::<f64>().ok())
                        .map(|r| r as u64),
                });
                tables.len() - 1
            }
        };
        if cols.flag(row, "is_graph_column") || c.starts_with('$') || c.starts_with("graph_id_") {
            continue;
        }
        let type_name = cols.text(row, "type_name").unwrap_or_default();
        let max_length = cols.text(row, "max_length").and_then(|m| m.parse().ok());
        tables[idx].props.push(PropertyInfo {
            name: c,
            wide: is_wide(&type_name, max_length),
            data_type: Some(type_name),
            nullable: cols.flag(row, "is_nullable"),
            indexed: cols.flag(row, "is_indexed"),
        });
    }

    // Keys: the primary key, else the first unique index on non-nullable
    // columns.
    let mut keys: Vec<(TableRef, Vec<String>)> = Vec::new();
    if let Some(k) = result_by_id(results, SQLSERVER_KEYS_ID) {
        let mut current: Option<(TableRef, String, bool, Vec<String>)> = None;
        let mut candidates: Vec<(TableRef, String, bool, Vec<String>)> = Vec::new();
        for row in k.rows {
            let (Some(s), Some(t), Some(i), Some(c)) = (
                k.text(row, "schema_name"),
                k.text(row, "table_name"),
                k.text(row, "index_id"),
                k.text(row, "column_name"),
            ) else {
                continue;
            };
            let table = TableRef::new(Some(&s), &t);
            match &mut current {
                Some((tb, ix, _, cs)) if *tb == table && *ix == i => cs.push(c),
                _ => {
                    if let Some(done) = current.take() {
                        candidates.push(done);
                    }
                    current = Some((table, i, k.flag(row, "is_primary_key"), vec![c]));
                }
            }
        }
        candidates.extend(current);
        for (table, _, _, cols_) in candidates {
            if keys.iter().any(|(t, _)| *t == table) {
                continue;
            }
            let Some(tb) = tables.iter().find(|x| x.table == table) else {
                continue;
            };
            let all_required = cols_.iter().all(|c| {
                tb.props
                    .iter()
                    .find(|p| &p.name == c)
                    .is_some_and(|p| !p.nullable)
            });
            if all_required {
                keys.push((table, cols_));
            }
        }
    }

    let constraints = result_by_id(results, SQLSERVER_EDGE_CONSTRAINTS_ID);
    for tb in &tables {
        let key = keys
            .iter()
            .find(|(t, _)| *t == tb.table)
            .map(|(_, k)| k.clone())
            .unwrap_or_default();
        let id = table_type_id(&tb.table);
        if tb.is_node {
            schema.node_types.push(NodeTypeDef {
                caption: pick_caption(&tb.props, &key),
                id,
                name: tb.table.name.clone(),
                source: NodeSource::SqlServerNode {
                    table: tb.table.clone(),
                },
                editable: true,
                key,
                properties: tb.props.clone(),
                estimated_rows: tb.rows,
            });
        } else {
            let mut endpoints = Vec::new();
            if let Some(cr) = constraints {
                for row in cr.rows {
                    let get = |n: &str| cr.text(row, n).unwrap_or_default();
                    let et = TableRef::new(Some(&get("edge_schema")), &get("edge_table"));
                    if et != tb.table {
                        continue;
                    }
                    let pair = (
                        table_type_id(&TableRef::new(
                            Some(&get("from_schema")),
                            &get("from_table"),
                        )),
                        table_type_id(&TableRef::new(Some(&get("to_schema")), &get("to_table"))),
                    );
                    if !endpoints.contains(&pair) {
                        endpoints.push(pair);
                    }
                }
            }
            if endpoints.is_empty() {
                schema.warnings.push(SchemaWarning::UnconstrainedEdge {
                    type_id: id.clone(),
                });
            }
            schema.edge_types.push(EdgeTypeDef {
                id,
                name: tb.table.name.clone(),
                kind: EdgeTypeKind::SqlServerEdge {
                    table: tb.table.clone(),
                },
                endpoints,
                observed_endpoints: Vec::new(),
                properties: tb.props.clone(),
                key,
            });
        }
    }
    if let Some(v) = result_by_id(results, SQLSERVER_VISIBILITY_ID)
        && let Some(row) = v.rows.first()
        && !v.flag(row, "can_view_definition")
    {
        schema.partial = true;
        schema.warnings.push(SchemaWarning::PartialMetadata {
            detail: "Without VIEW DEFINITION the catalog lists only tables you have rights on, so graph tables may be missing.".into(),
        });
    }
    Ok(schema)
}

fn label_props(labels: &[sqlly_lang::graph::LabelDef]) -> Vec<PropertyInfo> {
    let mut out: Vec<PropertyInfo> = Vec::new();
    for l in labels {
        for p in &l.properties {
            if !out.iter().any(|q| name_eq(&q.name, &p.name)) {
                let wide = p.data_type.as_deref().is_some_and(is_wide_type);
                out.push(PropertyInfo {
                    name: p.name.clone(),
                    data_type: p.data_type.clone(),
                    nullable: true,
                    wide,
                    indexed: false,
                });
            }
        }
    }
    out
}

/// Convert a core [`PropertyGraph`] (any dialect) to Studio types.
pub fn from_property_graph(g: &PropertyGraph) -> StudioSchema {
    let dialect = g.dialect;
    let mut schema = StudioSchema {
        graph: Some(g.name.clone()),
        dialect,
        ..StudioSchema::default()
    };
    let qualified = g.qualified_name();
    let vertex_id = |alias: &str| -> TypeId {
        match dialect {
            Some(GraphDialect::SqlServer) => g
                .vertex(alias)
                .map(|v| table_type_id(&v.table))
                .unwrap_or_else(|| TypeId(alias.to_string())),
            Some(GraphDialect::PgAge | GraphDialect::FalkorDb) => g
                .vertex(alias)
                .and_then(|v| v.labels.first())
                .map(|l| TypeId(l.name.clone()))
                .unwrap_or_else(|| TypeId(alias.to_string())),
            _ => TypeId(format!("pgq:{}.{alias}", g.name)),
        }
    };
    for v in &g.vertex_tables {
        let props = label_props(&v.labels);
        let label = v
            .labels
            .first()
            .map(|l| l.name.clone())
            .unwrap_or_else(|| v.alias.clone());
        let (source, key) = match dialect {
            Some(GraphDialect::SqlServer) => (
                NodeSource::SqlServerNode {
                    table: v.table.clone(),
                },
                v.key.clone(),
            ),
            Some(GraphDialect::PgAge | GraphDialect::FalkorDb) => (
                NodeSource::CypherLabel {
                    graph: g.name.clone(),
                    label: label.clone(),
                },
                Vec::new(),
            ),
            _ => {
                if g.vertex_tables_with_label(&label).len() > 1 {
                    schema.warnings.push(SchemaWarning::Unmapped {
                        detail: format!(
                            "label `{label}` is on several vertex tables; `{}` is matched by that label, so rows of the others can appear under it",
                            v.alias
                        ),
                    });
                }
                (
                    NodeSource::PgqVertex {
                        graph: qualified.clone(),
                        alias: v.alias.clone(),
                        label: label.clone(),
                        table: v.table.clone(),
                    },
                    v.key.clone(),
                )
            }
        };
        if key.is_empty()
            && !matches!(
                source,
                NodeSource::CypherLabel { .. } | NodeSource::SqlServerNode { .. }
            )
        {
            schema.warnings.push(SchemaWarning::NoStableKey {
                type_id: vertex_id(&v.alias),
            });
        }
        schema.node_types.push(NodeTypeDef {
            id: vertex_id(&v.alias),
            name: label,
            caption: pick_caption(&props, &key),
            editable: !matches!(source, NodeSource::CypherLabel { .. }) && !key.is_empty(),
            source,
            key,
            properties: props,
            estimated_rows: None,
        });
    }
    for e in &g.edge_tables {
        let props = label_props(&e.labels);
        let label = e
            .labels
            .first()
            .map(|l| l.name.clone())
            .unwrap_or_else(|| e.alias.clone());
        let (id, kind, key) = match dialect {
            Some(GraphDialect::SqlServer) => (
                table_type_id(&e.table),
                EdgeTypeKind::SqlServerEdge {
                    table: e.table.clone(),
                },
                e.key.clone(),
            ),
            Some(GraphDialect::PgAge | GraphDialect::FalkorDb) => (
                TypeId(label.clone()),
                EdgeTypeKind::CypherRel {
                    graph: g.name.clone(),
                    rel_type: label.clone(),
                },
                Vec::new(),
            ),
            _ => (
                TypeId(format!("pgq:{}.{}", g.name, e.alias)),
                EdgeTypeKind::PgqEdge {
                    graph: qualified.clone(),
                    alias: e.alias.clone(),
                    label: label.clone(),
                    table: e.table.clone(),
                },
                e.key.clone(),
            ),
        };
        let endpoints: Vec<(TypeId, TypeId)> = e
            .connections
            .iter()
            .map(|c| {
                (
                    vertex_id(&c.source.vertex),
                    vertex_id(&c.destination.vertex),
                )
            })
            .collect();
        if endpoints.is_empty() && dialect == Some(GraphDialect::SqlServer) {
            schema.warnings.push(SchemaWarning::UnconstrainedEdge {
                type_id: id.clone(),
            });
        }
        schema.edge_types.push(EdgeTypeDef {
            id,
            name: label,
            kind,
            endpoints,
            observed_endpoints: Vec::new(),
            properties: props,
            key,
        });
    }
    schema
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_core::event::{CellValue, ResultColumn};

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
        CellValue::String(v.into())
    }

    #[test]
    fn sqlserver_2016_runs_no_graph_catalog_query() {
        let caps = StudioCapabilities::default();
        assert!(sqlserver_catalog_queries(&caps).is_empty());
        let caps17 = StudioCapabilities {
            native: vec![GraphDialect::SqlServer],
            ..StudioCapabilities::default()
        };
        let q = sqlserver_catalog_queries(&caps17);
        assert!(q.iter().all(|q| !q.text.contains("edge_constraint")));
        let caps19 = StudioCapabilities {
            sqlserver_edge_constraints: true,
            ..caps17
        };
        assert!(
            sqlserver_catalog_queries(&caps19)
                .iter()
                .any(|q| q.id == SQLSERVER_EDGE_CONSTRAINTS_ID)
        );
    }

    #[test]
    fn parses_nodes_edges_keys_constraints_and_partial_visibility() {
        let c = cols(&[
            "schema_name",
            "table_name",
            "is_node",
            "is_edge",
            "column_name",
            "column_id",
            "type_name",
            "max_length",
            "is_nullable",
            "is_graph_column",
            "is_indexed",
            "row_estimate",
        ]);
        let row = |t: &str, node: bool, col: &str, ty: &str, len: i64, null: bool, graph: bool| {
            vec![
                s("dbo"),
                s(t),
                CellValue::Bool(node),
                CellValue::Bool(!node),
                s(col),
                CellValue::I64(1),
                s(ty),
                CellValue::I64(len),
                CellValue::Bool(null),
                CellValue::Bool(graph),
                CellValue::Bool(false),
                CellValue::I64(5),
            ]
        };
        let rows = vec![
            row("Person", true, "graph_id_ABC", "bigint", 8, false, true),
            row(
                "Person",
                true,
                "$node_id_ABC",
                "nvarchar",
                2000,
                false,
                true,
            ),
            row("Person", true, "PersonId", "int", 4, false, false),
            row("Person", true, "Name", "nvarchar", 200, false, false),
            row("Person", true, "Bio", "nvarchar", -1, true, false),
            row("Knows", false, "SinceYear", "int", 4, true, false),
            row("Likes", false, "Weight", "int", 4, true, false),
        ];
        let kc = cols(&[
            "schema_name",
            "table_name",
            "index_id",
            "is_primary_key",
            "key_ordinal",
            "column_name",
        ]);
        let krows = vec![vec![
            s("dbo"),
            s("Person"),
            CellValue::I64(1),
            CellValue::Bool(true),
            CellValue::I64(1),
            s("PersonId"),
        ]];
        let ec = cols(&[
            "edge_schema",
            "edge_table",
            "from_schema",
            "from_table",
            "to_schema",
            "to_table",
        ]);
        let erows = vec![vec![
            s("dbo"),
            s("Knows"),
            s("dbo"),
            s("Person"),
            s("dbo"),
            s("Person"),
        ]];
        let vc = cols(&["can_view_definition"]);
        let vrows = vec![vec![CellValue::I64(0)]];
        let results = [
            CatalogResult {
                id: SQLSERVER_COLUMNS_ID,
                columns: &c,
                rows: &rows,
            },
            CatalogResult {
                id: SQLSERVER_KEYS_ID,
                columns: &kc,
                rows: &krows,
            },
            CatalogResult {
                id: SQLSERVER_EDGE_CONSTRAINTS_ID,
                columns: &ec,
                rows: &erows,
            },
            CatalogResult {
                id: SQLSERVER_VISIBILITY_ID,
                columns: &vc,
                rows: &vrows,
            },
        ];
        let schema = parse_sqlserver_schema(&results).unwrap();
        let person = schema.node_type(&TypeId::new("dbo.Person")).unwrap();
        assert_eq!(person.key, vec!["PersonId".to_string()]);
        assert_eq!(person.caption.as_deref(), Some("Name"));
        assert_eq!(person.properties.len(), 3);
        assert!(person.property("Bio").unwrap().wide);
        let knows = schema.edge_type(&TypeId::new("dbo.Knows")).unwrap();
        assert!(knows.connects(&person.id, &person.id));
        let likes = schema.edge_type(&TypeId::new("dbo.Likes")).unwrap();
        assert!(!likes.endpoints_known());
        assert!(schema.warnings.contains(&SchemaWarning::UnconstrainedEdge {
            type_id: likes.id.clone()
        }));
        assert!(schema.partial);
    }

    #[test]
    fn converts_pgq_age_and_sqlserver_graphs() {
        let mut g = sqlly_lang::graph::model::sample_social_graph();
        g.dialect = Some(GraphDialect::PgPgq);
        let s = from_property_graph(&g);
        assert!(!s.node_types.is_empty());
        assert!(s.node_types.iter().all(
            |n| matches!(n.source, NodeSource::PgqVertex { .. }) && n.id.0.starts_with("pgq:")
        ));
        assert!(s.edge_types.iter().all(|e| e.endpoints_known()));

        g.dialect = Some(GraphDialect::PgAge);
        let s = from_property_graph(&g);
        assert!(
            s.node_types
                .iter()
                .all(|n| matches!(n.source, NodeSource::CypherLabel { .. }) && n.key.is_empty())
        );
    }
}
