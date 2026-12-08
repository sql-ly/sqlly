//! Grid ↔ graph linked selection (feature 14).
//!
//! Every node and edge remembers the result rows it came from
//! ([`GraphResult`] row back-references). Selecting grid rows highlights
//! their elements; selecting an element selects its rows. Rows added by
//! expanding (feature 11) are numbered past the grid's last row, so they
//! never map to a grid row.

use super::super::result::GraphResult;
use std::collections::{BTreeSet, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GraphElement {
    Node(String),
    Edge(String),
}

impl GraphElement {
    pub fn id(&self) -> &str {
        match self {
            GraphElement::Node(id) | GraphElement::Edge(id) => id,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LinkedSelection {
    /// Grid rows (sorted, only rows that exist in the grid).
    pub rows: Vec<usize>,
    pub nodes: BTreeSet<String>,
    pub edges: BTreeSet<String>,
    /// The element the user clicked, when the selection started in the graph.
    pub focus: Option<GraphElement>,
}

impl LinkedSelection {
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty() && self.edges.is_empty() && self.rows.is_empty()
    }

    /// Grid → graph: the elements of the selected rows.
    pub fn from_rows(graph: &GraphResult, rows: &[usize]) -> Self {
        let set: HashSet<usize> = rows.iter().copied().collect();
        let mut sorted: Vec<usize> = set.iter().copied().collect();
        sorted.sort_unstable();
        let hit = |r: &[usize]| r.iter().any(|x| set.contains(x));
        LinkedSelection {
            rows: sorted,
            nodes: graph
                .nodes
                .iter()
                .filter(|n| hit(&n.rows))
                .map(|n| n.id.clone())
                .collect(),
            edges: graph
                .edges
                .iter()
                .filter(|e| hit(&e.rows))
                .map(|e| e.id.clone())
                .collect(),
            focus: None,
        }
    }

    /// Graph → grid: the clicked element (an edge brings its endpoints) and
    /// the grid rows it came from.
    pub fn from_element(graph: &GraphResult, el: GraphElement, grid_rows: usize) -> Self {
        let mut s = LinkedSelection::default();
        let rows: &[usize] = match &el {
            GraphElement::Node(id) => match graph.node(id) {
                Some(n) => {
                    s.nodes.insert(n.id.clone());
                    &n.rows
                }
                None => &[],
            },
            GraphElement::Edge(id) => match graph.edge(id) {
                Some(e) => {
                    s.edges.insert(e.id.clone());
                    s.nodes.insert(e.source.clone());
                    s.nodes.insert(e.target.clone());
                    &e.rows
                }
                None => &[],
            },
        };
        let mut rows: Vec<usize> = rows.iter().copied().filter(|r| *r < grid_rows).collect();
        rows.sort_unstable();
        rows.dedup();
        s.rows = rows;
        s.focus = Some(el);
        s
    }

    /// The grid row to select and scroll to.
    pub fn first_grid_row(&self) -> Option<usize> {
        self.rows.first().copied()
    }

    pub fn has_node(&self, id: &str) -> bool {
        self.nodes.contains(id)
    }

    pub fn has_edge(&self, id: &str) -> bool {
        self.edges.contains(id)
    }

    /// Draw everything outside the selection faded?
    pub fn dims_others(&self) -> bool {
        !self.nodes.is_empty() || !self.edges.is_empty()
    }
}

/// A node, its neighbours and the edges between them (hover highlight).
pub fn neighborhood(graph: &GraphResult, id: &str) -> (BTreeSet<String>, BTreeSet<String>) {
    let mut nodes = BTreeSet::from([id.to_string()]);
    let mut edges = BTreeSet::new();
    for e in &graph.edges {
        if e.source == id || e.target == id {
            edges.insert(e.id.clone());
            nodes.insert(e.source.clone());
            nodes.insert(e.target.clone());
        }
    }
    (nodes, edges)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::result::{GraphEdge, GraphNode};
    use serde_json::Map;

    fn g() -> GraphResult {
        let mut g = GraphResult::default();
        for (id, rows) in [("a", vec![0, 1]), ("b", vec![0]), ("c", vec![1, 7])] {
            g.upsert_node(GraphNode {
                id: id.into(),
                labels: vec![],
                properties: Map::new(),
                rows,
            });
        }
        for (id, s, t, rows) in [("ab", "a", "b", vec![0]), ("ac", "a", "c", vec![1, 7])] {
            g.upsert_edge(GraphEdge {
                id: id.into(),
                label: None,
                source: s.into(),
                target: t.into(),
                properties: Map::new(),
                rows,
            });
        }
        g
    }

    #[test]
    fn rows_to_elements() {
        let s = LinkedSelection::from_rows(&g(), &[1, 1]);
        assert_eq!(s.rows, vec![1]);
        assert_eq!(s.nodes.iter().collect::<Vec<_>>(), vec!["a", "c"]);
        assert_eq!(s.edges.iter().collect::<Vec<_>>(), vec!["ac"]);
        assert!(s.dims_others());
        let none = LinkedSelection::from_rows(&g(), &[42]);
        assert!(!none.dims_others());
    }

    #[test]
    fn element_to_rows_skips_expanded_rows() {
        let s = LinkedSelection::from_element(&g(), GraphElement::Node("c".into()), 5);
        assert_eq!(s.rows, vec![1], "row 7 came from an expansion");
        assert_eq!(s.first_grid_row(), Some(1));
        let e = LinkedSelection::from_element(&g(), GraphElement::Edge("ab".into()), 5);
        assert!(e.has_edge("ab") && e.has_node("a") && e.has_node("b"));
        assert_eq!(e.focus.as_ref().map(GraphElement::id), Some("ab"));
        let missing = LinkedSelection::from_element(&g(), GraphElement::Node("zz".into()), 5);
        assert!(missing.rows.is_empty() && missing.nodes.is_empty());
    }

    #[test]
    fn neighborhood_of_a_hub() {
        let (n, e) = neighborhood(&g(), "a");
        assert_eq!(n.len(), 3);
        assert_eq!(e.len(), 2);
        let (n, e) = neighborhood(&g(), "b");
        assert_eq!(n.iter().collect::<Vec<_>>(), vec!["a", "b"]);
        assert_eq!(e.len(), 1);
    }
}
