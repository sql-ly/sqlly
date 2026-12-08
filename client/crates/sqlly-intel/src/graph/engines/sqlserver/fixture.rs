//! Test fixture: the `GraphDemo` database from
//! `crates/sqlly-engines/tests/fixtures/graph/sqlserver_social.sql`, loaded
//! through the real catalog parser from canned `sys.*` rows.

use super::{COLUMNS_QUERY_ID, CONNECTIONS_QUERY_ID, SqlServerGraph};
use crate::graph::catalog::{CatalogResult, GraphCatalog};
use sqlly_core::event::{CellValue, ResultColumn};
use sqlly_lang::graph::PropertyGraph;

pub fn col(n: &str) -> ResultColumn {
    ResultColumn {
        name: n.into(),
        data_type: String::new(),
        nullable: true,
    }
}

pub fn cols(names: &[&str]) -> Vec<ResultColumn> {
    names.iter().map(|n| col(n)).collect()
}

pub fn s(v: &str) -> CellValue {
    CellValue::String(v.into())
}

/// (table, is_node, [(column, type, is_pk)])
type TableSpec<'a> = (&'a str, bool, &'a [(&'a str, &'a str, bool)]);

pub fn demo_graph() -> PropertyGraph {
    let tables: &[TableSpec] = &[
        (
            "Person",
            true,
            &[
                ("id", "int", true),
                ("name", "nvarchar", false),
                ("age", "int", false),
            ],
        ),
        (
            "City",
            true,
            &[
                ("id", "int", true),
                ("name", "nvarchar", false),
                ("country", "nvarchar", false),
            ],
        ),
        (
            "Company",
            true,
            &[("id", "int", true), ("name", "nvarchar", false)],
        ),
        ("friendOf", false, &[("since", "int", false)]),
        ("livesIn", false, &[]),
        ("worksAt", false, &[("role", "nvarchar", false)]),
        ("locatedIn", false, &[]),
    ];
    let columns = cols(&[
        "schema_name",
        "table_name",
        "is_node",
        "is_edge",
        "column_name",
        "column_id",
        "type_name",
        "is_graph_column",
        "is_pk",
    ]);
    let mut rows = Vec::new();
    for (t, node, cs) in tables {
        let graph_cols: &[&str] = if *node {
            &["graph_id_1", "$node_id_1"]
        } else {
            &[
                "graph_id_2",
                "$edge_id_2",
                "from_obj_id_2",
                "from_id_2",
                "$from_id_2",
                "to_obj_id_2",
                "to_id_2",
                "$to_id_2",
            ]
        };
        let mut n = 0;
        for g in graph_cols {
            n += 1;
            rows.push(vec![
                s("dbo"),
                s(t),
                CellValue::Bool(*node),
                CellValue::Bool(!node),
                s(g),
                CellValue::I64(n),
                s("bigint"),
                CellValue::Bool(true),
                CellValue::Bool(false),
            ]);
        }
        for (c, ty, pk) in *cs {
            n += 1;
            rows.push(vec![
                s("dbo"),
                s(t),
                CellValue::Bool(*node),
                CellValue::Bool(!node),
                s(c),
                CellValue::I64(n),
                s(ty),
                CellValue::Bool(false),
                CellValue::Bool(*pk),
            ]);
        }
    }
    let ccols = cols(&[
        "edge_schema",
        "edge_table",
        "from_schema",
        "from_table",
        "to_schema",
        "to_table",
    ]);
    let crows: Vec<Vec<CellValue>> = [
        ("friendOf", "Person", "Person"),
        ("livesIn", "Person", "City"),
        ("worksAt", "Person", "Company"),
        ("locatedIn", "Company", "City"),
    ]
    .iter()
    .map(|(e, f, t)| vec![s("dbo"), s(e), s("dbo"), s(f), s("dbo"), s(t)])
    .collect();
    SqlServerGraph
        .parse_graphs(&[
            CatalogResult {
                id: COLUMNS_QUERY_ID,
                columns: &columns,
                rows: &rows,
            },
            CatalogResult {
                id: CONNECTIONS_QUERY_ID,
                columns: &ccols,
                rows: &crows,
            },
        ])
        .expect("catalog parses")
        .remove(0)
}
