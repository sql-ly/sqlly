//! The SQL Server graph as schema-tree rows (feature 6) and the scripts its
//! context menu opens.
//!
//! SQL Server has no named graph object, so the tree shows one "Graph"
//! folder per database with "Node tables" and "Edge tables" under it. Each
//! node table lists its columns, its `$node_id` pseudo-column and the edge
//! tables that leave and arrive; each edge table lists its `CONNECTION`
//! pairs, its columns and `$edge_id` / `$from_id` / `$to_id`.

use super::SqlServerGraph;
use crate::graph::sqlgen::GraphSqlGen;
use serde::Serialize;
use sqlly_lang::graph::{EdgeTable, PropertyGraph, VertexTable, name_eq};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum TreeKind {
    Folder,
    NodeTable,
    EdgeTable,
    Column,
    PseudoColumn,
    /// `Person → City` under an edge table, or an edge under a node table.
    Connection,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TreeEntry {
    pub depth: u8,
    pub kind: TreeKind,
    pub label: String,
    pub detail: Option<String>,
    /// Graph element alias this row belongs to (for context menus).
    pub element: Option<String>,
}

fn entry(
    depth: u8,
    kind: TreeKind,
    label: impl Into<String>,
    detail: Option<String>,
    element: Option<&str>,
) -> TreeEntry {
    TreeEntry {
        depth,
        kind,
        label: label.into(),
        detail,
        element: element.map(str::to_string),
    }
}

fn vertex_name(g: &PropertyGraph, alias: &str) -> String {
    g.vertex(alias)
        .map_or(alias.to_string(), |v| v.table.name.clone())
}

fn columns(
    depth: u8,
    labels: &[sqlly_lang::graph::LabelDef],
    key: &[String],
    element: &str,
    out: &mut Vec<TreeEntry>,
) {
    let mut seen: Vec<&str> = Vec::new();
    for p in labels.iter().flat_map(|l| &l.properties) {
        if seen.iter().any(|s| name_eq(s, &p.name)) {
            continue;
        }
        seen.push(&p.name);
        let mut detail = p.data_type.clone().unwrap_or_default();
        if key.iter().any(|k| name_eq(k, &p.name)) {
            detail = format!("{detail}, PK").trim_start_matches(", ").to_string();
        }
        out.push(entry(
            depth,
            TreeKind::Column,
            &p.name,
            Some(detail).filter(|d| !d.is_empty()),
            Some(element),
        ));
    }
}

/// Flattened tree rows, depth-first.
pub fn schema_tree_entries(g: &PropertyGraph) -> Vec<TreeEntry> {
    let mut out = vec![entry(
        0,
        TreeKind::Folder,
        "Graph",
        Some(format!(
            "{} node, {} edge tables",
            g.vertex_tables.len(),
            g.edge_tables.len()
        )),
        None,
    )];
    out.push(entry(1, TreeKind::Folder, "Node tables", None, None));
    for v in &g.vertex_tables {
        out.push(entry(
            2,
            TreeKind::NodeTable,
            v.table.display(),
            None,
            Some(&v.alias),
        ));
        out.push(entry(
            3,
            TreeKind::PseudoColumn,
            "$node_id",
            Some("node id (JSON)".into()),
            Some(&v.alias),
        ));
        columns(3, &v.labels, &v.key, &v.alias, &mut out);
        for (e, outgoing, other) in edges_of(g, v) {
            let label = if outgoing {
                format!("{} → {}", e.table.name, other)
            } else {
                format!("{} ← {}", e.table.name, other)
            };
            out.push(entry(
                3,
                TreeKind::Connection,
                label,
                Some(if outgoing { "out" } else { "in" }.into()),
                Some(&e.alias),
            ));
        }
    }
    out.push(entry(1, TreeKind::Folder, "Edge tables", None, None));
    for e in &g.edge_tables {
        out.push(entry(
            2,
            TreeKind::EdgeTable,
            e.table.display(),
            None,
            Some(&e.alias),
        ));
        if e.is_unconstrained() {
            out.push(entry(
                3,
                TreeKind::Connection,
                "any → any",
                Some("no CONNECTION constraint".into()),
                Some(&e.alias),
            ));
        }
        for c in &e.connections {
            out.push(entry(
                3,
                TreeKind::Connection,
                format!(
                    "{} → {}",
                    vertex_name(g, &c.source.vertex),
                    vertex_name(g, &c.destination.vertex)
                ),
                Some("CONNECTION".into()),
                Some(&e.alias),
            ));
        }
        for p in ["$edge_id", "$from_id", "$to_id"] {
            out.push(entry(3, TreeKind::PseudoColumn, p, None, Some(&e.alias)));
        }
        columns(3, &e.labels, &e.key, &e.alias, &mut out);
    }
    out
}

/// (edge table, outgoing?, other node table name) for a node table.
fn edges_of<'g>(g: &'g PropertyGraph, v: &VertexTable) -> Vec<(&'g EdgeTable, bool, String)> {
    let mut out = Vec::new();
    for e in &g.edge_tables {
        for c in &e.connections {
            if name_eq(&c.source.vertex, &v.alias) {
                out.push((e, true, vertex_name(g, &c.destination.vertex)));
            }
            if name_eq(&c.destination.vertex, &v.alias) && !name_eq(&c.source.vertex, &v.alias) {
                out.push((e, false, vertex_name(g, &c.source.vertex)));
            }
        }
    }
    out
}

/// "Select edges" on an edge table: one MATCH per CONNECTION pair (or one
/// generic query for an unconstrained edge), `TOP (limit)` rows each.
pub fn select_edges_sql(g: &PropertyGraph, edge_alias: &str, limit: u32) -> Option<String> {
    let sqlgen_ = SqlServerGraph;
    let e = g.edge(edge_alias)?;
    let et = sqlgen_.table_name(&e.table);
    let mut parts = Vec::new();
    let pairs: Vec<(String, String)> = if e.is_unconstrained() {
        let any = g.vertex_tables.first()?;
        vec![(any.alias.clone(), any.alias.clone())]
    } else {
        e.connections
            .iter()
            .map(|c| (c.source.vertex.clone(), c.destination.vertex.clone()))
            .collect()
    };
    for (f, t) in pairs {
        let (Some(fv), Some(tv)) = (g.vertex(&f), g.vertex(&t)) else {
            continue;
        };
        parts.push(format!(
            "SELECT TOP ({limit}) a.*, e.*, b.*\nFROM {} AS a, {et} AS e, {} AS b\nWHERE MATCH(a-(e)->b);",
            sqlgen_.table_name(&fv.table),
            sqlgen_.table_name(&tv.table)
        ));
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// "Neighbours" on a node table: every edge in and out, as one query each.
pub fn neighbours_sql(g: &PropertyGraph, vertex_alias: &str, limit: u32) -> Option<String> {
    let sqlgen_ = SqlServerGraph;
    let v = g.vertex(vertex_alias)?;
    let vt = sqlgen_.table_name(&v.table);
    let parts: Vec<String> = edges_of(g, v)
        .into_iter()
        .filter_map(|(e, outgoing, other)| {
            let o = g.vertex_tables.iter().find(|x| x.table.name == other)?;
            let arrow = if outgoing { "n-(e)->m" } else { "n<-(e)-m" };
            Some(format!(
                "SELECT TOP ({limit}) n.*, e.*, m.*\nFROM {vt} AS n, {} AS e, {} AS m\nWHERE MATCH({arrow});",
                sqlgen_.table_name(&e.table),
                sqlgen_.table_name(&o.table)
            ))
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::engines::sqlserver::fixture::demo_graph;

    #[test]
    fn tree_lists_nodes_edges_and_connections() {
        let rows = schema_tree_entries(&demo_graph());
        let text: Vec<String> = rows
            .iter()
            .map(|r| format!("{}{}", "  ".repeat(r.depth as usize), r.label))
            .collect();
        let joined = text.join("\n");
        for want in [
            "Graph",
            "  Node tables",
            "    dbo.Person",
            "      $node_id",
            "      friendOf → Person",
            "      livesIn → City",
            "    dbo.City",
            "      livesIn ← Person",
            "      locatedIn ← Company",
            "  Edge tables",
            "    dbo.friendOf",
            "      Person → Person",
            "      $from_id",
        ] {
            assert!(
                text.iter().any(|t| t == want),
                "missing {want:?} in\n{joined}"
            );
        }
        let id = rows
            .iter()
            .find(|r| r.label == "id" && r.element.as_deref() == Some("Person"))
            .unwrap();
        assert_eq!(id.detail.as_deref(), Some("int, PK"));
        assert_eq!(rows[0].detail.as_deref(), Some("3 node, 4 edge tables"));
    }

    #[test]
    fn context_menu_scripts() {
        let g = demo_graph();
        assert_eq!(
            select_edges_sql(&g, "livesIn", 100).unwrap(),
            "SELECT TOP (100) a.*, e.*, b.*\nFROM dbo.Person AS a, dbo.livesIn AS e, dbo.City AS b\nWHERE MATCH(a-(e)->b);"
        );
        let n = neighbours_sql(&g, "City", 50).unwrap();
        assert!(n.contains("WHERE MATCH(n<-(e)-m);"), "{n}");
        assert_eq!(n.matches("SELECT").count(), 2);
        assert!(select_edges_sql(&g, "nope", 1).is_none());
    }
}
