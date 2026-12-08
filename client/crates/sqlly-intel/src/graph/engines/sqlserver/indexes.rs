//! Existing indexes on graph tables, for the edge-index advisor (feature 19).
//!
//! SQL Server stores the pseudo-columns as hidden internal columns:
//! `CREATE INDEX … ON friendOf ($from_id, $to_id)` is recorded in
//! `sys.index_columns` as `from_obj_id_<hex>, from_id_<hex>, to_obj_id_<hex>,
//! to_id_<hex>`, and every node or edge table gets a
//! `GRAPH_UNIQUE_INDEX_<hex>` on `graph_id_<hex>`. [`parse_existing_indexes`]
//! folds those back to `$from_id` / `$to_id` / `$node_id` / `$edge_id` so
//! [`super::SqlServerGraph::index_advice`] can tell what is already covered.

use super::resolve::{GraphTableKind, table_kind};
use crate::graph::catalog::{CatalogQuery, CatalogResult};
use crate::graph::sqlgen::ExistingIndex;
use sqlly_lang::graph::{PropertyGraph, TableRef};

pub const INDEXES_QUERY_ID: &str = "tsql.graph.indexes";

/// Index key columns of every node and edge table, in key order.
pub fn existing_indexes_query() -> CatalogQuery {
    CatalogQuery::new(
        INDEXES_QUERY_ID,
        "SELECT s.name AS schema_name, t.name AS table_name, i.name AS index_name, \
         i.is_unique, i.type_desc, c.name AS column_name, ic.key_ordinal \
         FROM sys.tables t \
         JOIN sys.schemas s ON s.schema_id = t.schema_id \
         JOIN sys.indexes i ON i.object_id = t.object_id AND i.index_id > 0 \
         JOIN sys.index_columns ic ON ic.object_id = i.object_id AND ic.index_id = i.index_id AND ic.key_ordinal > 0 \
         JOIN sys.columns c ON c.object_id = ic.object_id AND c.column_id = ic.column_id \
         WHERE t.is_node = 1 OR t.is_edge = 1 \
         ORDER BY s.name, t.name, i.index_id, ic.key_ordinal",
    )
}

/// The pseudo-column an internal graph column belongs to: `$from_id`,
/// `$to_id`, `$node_id`, `$edge_id`, or `$graph_id` for `graph_id_<hex>`
/// (node or edge id, depending on the table). `None` for user columns.
pub fn graph_column(name: &str) -> Option<&'static str> {
    let n = name.to_ascii_lowercase();
    let has = |p: &str| n == p || (n.starts_with(p) && n.as_bytes().get(p.len()) == Some(&b'_'));
    if has("$from_id") || has("from_obj_id") || has("from_id") {
        Some("$from_id")
    } else if has("$to_id") || has("to_obj_id") || has("to_id") {
        Some("$to_id")
    } else if has("$node_id") {
        Some("$node_id")
    } else if has("$edge_id") {
        Some("$edge_id")
    } else if has("graph_id") {
        Some("$graph_id")
    } else {
        None
    }
}

/// One index on a graph table, columns normalised to pseudo-columns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphTableIndex {
    pub table: TableRef,
    pub name: String,
    pub unique: bool,
    pub columns: Vec<String>,
    /// The engine's own `GRAPH_UNIQUE_INDEX_…` (never suggested or dropped).
    pub system: bool,
}

pub fn parse_indexes(result: &CatalogResult<'_>, graph: &PropertyGraph) -> Vec<GraphTableIndex> {
    let mut out: Vec<GraphTableIndex> = Vec::new();
    for row in result.rows {
        let (Some(schema), Some(table), Some(index), Some(column)) = (
            result.text(row, "schema_name"),
            result.text(row, "table_name"),
            result.text(row, "index_name"),
            result.text(row, "column_name"),
        ) else {
            continue;
        };
        let tref = TableRef::new(Some(&schema), &table);
        let col = match graph_column(&column) {
            Some("$graph_id") => match table_kind(graph, &tref) {
                GraphTableKind::Edge(_) => "$edge_id".to_string(),
                _ => "$node_id".to_string(),
            },
            Some(p) => p.to_string(),
            None => column,
        };
        let same = out
            .last()
            .is_some_and(|ix| ix.table == tref && ix.name == index);
        if !same {
            out.push(GraphTableIndex {
                table: tref,
                system: index.to_ascii_uppercase().starts_with("GRAPH_UNIQUE_INDEX"),
                name: index,
                unique: result.flag(row, "is_unique"),
                columns: Vec::new(),
            });
        }
        let ix = out.last_mut().expect("pushed above");
        // from_obj_id + from_id are one pseudo-column.
        if ix.columns.last() != Some(&col) {
            ix.columns.push(col);
        }
    }
    out
}

/// [`parse_indexes`] in the shape `GraphSqlGen::index_advice` takes.
pub fn parse_existing_indexes(
    result: &CatalogResult<'_>,
    graph: &PropertyGraph,
) -> Vec<ExistingIndex> {
    parse_indexes(result, graph)
        .into_iter()
        .map(|ix| ExistingIndex {
            table: ix.table,
            columns: ix.columns,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::engines::sqlserver::SqlServerGraph;
    use crate::graph::engines::sqlserver::fixture::{cols, demo_graph, s};
    use crate::graph::sqlgen::GraphSqlGen;
    use sqlly_core::event::CellValue;

    #[test]
    fn internal_columns_fold_to_pseudo_columns() {
        // The rows SQL Server 2022 returns after
        // CREATE INDEX ix_test ON dbo.friendOf ($from_id, $to_id).
        let columns = cols(&[
            "schema_name",
            "table_name",
            "index_name",
            "is_unique",
            "type_desc",
            "column_name",
            "key_ordinal",
        ]);
        let row = |ix: &str, c: &str, u: bool| {
            vec![
                s("dbo"),
                s("friendOf"),
                s(ix),
                CellValue::Bool(u),
                s("NONCLUSTERED"),
                s(c),
                CellValue::I64(1),
            ]
        };
        let rows = vec![
            row("GRAPH_UNIQUE_INDEX_56FC988C", "graph_id_205DBEBD7AC9", true),
            row("ix_test", "from_obj_id_1FF92605595440CE", false),
            row("ix_test", "from_id_592D3EA2711648C7", false),
            row("ix_test", "to_obj_id_9BE2CA11FDDC44B7", false),
            row("ix_test", "to_id_7AAECB71ABE548E3", false),
        ];
        let r = CatalogResult {
            id: INDEXES_QUERY_ID,
            columns: &columns,
            rows: &rows,
        };
        let g = demo_graph();
        let ix = parse_indexes(&r, &g);
        assert_eq!(ix.len(), 2);
        assert!(ix[0].system);
        assert_eq!(ix[0].columns, vec!["$edge_id"]);
        assert_eq!(ix[1].columns, vec!["$from_id", "$to_id"]);
        // The advisor now sees $from_id covered and only asks for ($to_id, $from_id).
        let advice = SqlServerGraph.index_advice(&g, &parse_existing_indexes(&r, &g));
        let friend: Vec<&str> = advice
            .iter()
            .filter(|a| a.table.name == "friendOf")
            .map(|a| a.ddl.as_str())
            .collect();
        assert_eq!(
            friend,
            vec!["CREATE INDEX ix_friendOf_to_from ON dbo.friendOf ($to_id, $from_id)"]
        );
        assert_eq!(advice.len(), 7, "4 edge tables x 2 minus the covered one");
    }

    #[test]
    fn graph_column_names() {
        assert_eq!(graph_column("from_id_592D"), Some("$from_id"));
        assert_eq!(graph_column("$to_id_64B9"), Some("$to_id"));
        assert_eq!(graph_column("to_idx"), None);
        assert_eq!(graph_column("graph_id_X"), Some("$graph_id"));
        assert_eq!(graph_column("name"), None);
    }
}
