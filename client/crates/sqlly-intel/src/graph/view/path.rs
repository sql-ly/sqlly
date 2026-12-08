//! Path view (feature 12): a result path as a left-to-right chain of
//! steps — node, edge, node, … — with each step's label and properties and
//! whether the edge points along the chain or against it.
//!
//! Paths come from [`GraphResult::paths`]. Extraction records nodes and
//! edges in binding order, which is pattern order for SQL/PGQ and Cypher
//! results; when consecutive nodes are not joined by the edge between them
//! (a hand-written projection in another order) the chain is rebuilt by
//! walking the path's edges.

use super::super::result::{GraphPath, GraphResult};
use super::style::{caption_for, value_text};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, PartialEq)]
pub enum PathStep {
    Node {
        id: String,
        label: Option<String>,
        caption: String,
        properties: Vec<(String, String)>,
    },
    Edge {
        id: String,
        label: Option<String>,
        /// The edge points left-to-right (source before target in the chain).
        forward: bool,
        properties: Vec<(String, String)>,
    },
}

impl PathStep {
    pub fn id(&self) -> &str {
        match self {
            PathStep::Node { id, .. } | PathStep::Edge { id, .. } => id,
        }
    }

    pub fn is_node(&self) -> bool {
        matches!(self, PathStep::Node { .. })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PathChain {
    /// Result row the path came from.
    pub row: usize,
    pub steps: Vec<PathStep>,
}

impl PathChain {
    pub fn hops(&self) -> usize {
        self.steps.iter().filter(|s| !s.is_node()).count()
    }

    pub fn node_ids(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter(|s| s.is_node())
            .map(PathStep::id)
            .collect()
    }

    pub fn edge_ids(&self) -> Vec<&str> {
        self.steps
            .iter()
            .filter(|s| !s.is_node())
            .map(PathStep::id)
            .collect()
    }
}

fn props(map: &serde_json::Map<String, serde_json::Value>) -> Vec<(String, String)> {
    map.iter()
        .map(|(k, v)| (k.clone(), value_text(v)))
        .collect()
}

fn node_step(graph: &GraphResult, id: &str) -> PathStep {
    match graph.node(id) {
        Some(n) => PathStep::Node {
            id: id.to_string(),
            label: n.labels.first().cloned(),
            caption: caption_for(n, None),
            properties: props(&n.properties),
        },
        None => PathStep::Node {
            id: id.to_string(),
            label: None,
            caption: id.split_once(':').map_or(id, |(_, k)| k).to_string(),
            properties: Vec::new(),
        },
    }
}

fn edge_step(graph: &GraphResult, id: &str, from: Option<&str>) -> PathStep {
    match graph.edge(id) {
        Some(e) => PathStep::Edge {
            id: id.to_string(),
            label: e.label.clone(),
            forward: from.is_none_or(|f| e.source == f || e.target != f),
            properties: props(&e.properties),
        },
        None => PathStep::Edge {
            id: id.to_string(),
            label: None,
            forward: true,
            properties: Vec::new(),
        },
    }
}

/// Is `nodes[i] — edges[i] — nodes[i+1]` a real hop for every i?
fn in_order(graph: &GraphResult, path: &GraphPath) -> bool {
    path.edges.iter().enumerate().all(|(i, eid)| {
        let (Some(a), Some(b)) = (path.nodes.get(i), path.nodes.get(i + 1)) else {
            return true;
        };
        graph.edge(eid).is_none_or(|e| {
            (e.source == *a && e.target == *b) || (e.source == *b && e.target == *a)
        })
    })
}

/// Node order by walking the path's edges from an end (a node touched once).
fn walk(graph: &GraphResult, path: &GraphPath) -> Option<(Vec<String>, Vec<String>)> {
    let edges: Vec<_> = path
        .edges
        .iter()
        .map(|id| graph.edge(id))
        .collect::<Option<Vec<_>>>()?;
    let mut touch: HashMap<&str, usize> = HashMap::new();
    for e in &edges {
        *touch.entry(e.source.as_str()).or_default() += 1;
        *touch.entry(e.target.as_str()).or_default() += 1;
    }
    let start = path
        .nodes
        .iter()
        .find(|n| touch.get(n.as_str()) == Some(&1))
        .or_else(|| path.nodes.first())?
        .clone();
    let mut nodes = vec![start.clone()];
    let mut order = Vec::new();
    let mut used: HashSet<usize> = HashSet::new();
    let mut cur = start;
    while used.len() < edges.len() {
        let (k, next) = edges.iter().enumerate().find_map(|(k, e)| {
            if used.contains(&k) {
                None
            } else if e.source == cur {
                Some((k, e.target.clone()))
            } else if e.target == cur {
                Some((k, e.source.clone()))
            } else {
                None
            }
        })?;
        used.insert(k);
        order.push(path.edges[k].clone());
        nodes.push(next.clone());
        cur = next;
    }
    Some((nodes, order))
}

/// The chain for one recorded path.
pub fn chain(graph: &GraphResult, path: &GraphPath) -> PathChain {
    let (nodes, edges) = if in_order(graph, path) {
        (path.nodes.clone(), path.edges.clone())
    } else {
        walk(graph, path).unwrap_or_else(|| (path.nodes.clone(), path.edges.clone()))
    };
    let mut steps = Vec::with_capacity(nodes.len() + edges.len());
    for (i, n) in nodes.iter().enumerate() {
        steps.push(node_step(graph, n));
        if let Some(e) = edges.get(i) {
            steps.push(edge_step(graph, e, Some(n)));
        }
    }
    for e in edges.iter().skip(nodes.len()) {
        steps.push(edge_step(graph, e, None));
    }
    PathChain {
        row: path.row,
        steps,
    }
}

/// Chains for the paths found in result row `row`.
pub fn chains_for_row(graph: &GraphResult, row: usize) -> Vec<PathChain> {
    graph
        .paths
        .iter()
        .filter(|p| p.row == row)
        .map(|p| chain(graph, p))
        .collect()
}

/// Every path, in result order.
pub fn all_chains(graph: &GraphResult) -> Vec<PathChain> {
    graph.paths.iter().map(|p| chain(graph, p)).collect()
}

/// Shortest path between two loaded nodes, ignoring direction (for "how
/// are these two connected" in the loaded picture). `None` when they are
/// not connected or either is missing.
pub fn shortest_between(graph: &GraphResult, from: &str, to: &str) -> Option<PathChain> {
    graph.node(from)?;
    graph.node(to)?;
    let mut adj: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for e in &graph.edges {
        adj.entry(e.source.as_str())
            .or_default()
            .push((e.target.as_str(), e.id.as_str()));
        adj.entry(e.target.as_str())
            .or_default()
            .push((e.source.as_str(), e.id.as_str()));
    }
    let mut prev: HashMap<&str, (&str, &str)> = HashMap::new();
    let mut queue = std::collections::VecDeque::from([from]);
    let mut seen: HashSet<&str> = HashSet::from([from]);
    while let Some(n) = queue.pop_front() {
        if n == to {
            break;
        }
        for &(m, e) in adj.get(n).map(Vec::as_slice).unwrap_or(&[]) {
            if seen.insert(m) {
                prev.insert(m, (n, e));
                queue.push_back(m);
            }
        }
    }
    if !seen.contains(to) {
        return None;
    }
    let mut nodes = vec![to.to_string()];
    let mut edges = Vec::new();
    let mut cur = to;
    while cur != from {
        let (p, e) = prev[cur];
        edges.push(e.to_string());
        nodes.push(p.to_string());
        cur = p;
    }
    nodes.reverse();
    edges.reverse();
    Some(chain(
        graph,
        &GraphPath {
            nodes,
            edges,
            row: usize::MAX,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::result::{GraphEdge, GraphNode};
    use serde_json::{Map, json};

    fn g() -> GraphResult {
        let mut g = GraphResult::default();
        for (id, name) in [("p:1", "Ann"), ("p:2", "Bob"), ("c:9", "Acme")] {
            let mut props = Map::new();
            props.insert("name".into(), json!(name));
            g.upsert_node(GraphNode {
                id: id.into(),
                labels: vec![
                    if id.starts_with('p') {
                        "Person"
                    } else {
                        "Company"
                    }
                    .into(),
                ],
                properties: props,
                rows: vec![0],
            });
        }
        let mut since = Map::new();
        since.insert("since".into(), json!(2019));
        g.upsert_edge(GraphEdge {
            id: "k".into(),
            label: Some("Knows".into()),
            source: "p:1".into(),
            target: "p:2".into(),
            properties: since,
            rows: vec![0],
        });
        g.upsert_edge(GraphEdge {
            id: "w".into(),
            label: Some("WorksAt".into()),
            source: "c:9".into(),
            target: "p:2".into(),
            properties: Map::new(),
            rows: vec![0],
        });
        g
    }

    #[test]
    fn chain_interleaves_with_directions_and_properties() {
        let mut graph = g();
        graph.paths.push(GraphPath {
            nodes: vec!["p:1".into(), "p:2".into(), "c:9".into()],
            edges: vec!["k".into(), "w".into()],
            row: 0,
        });
        let chains = chains_for_row(&graph, 0);
        assert_eq!(chains.len(), 1);
        let c = &chains[0];
        assert_eq!(c.hops(), 2);
        assert_eq!(c.node_ids(), vec!["p:1", "p:2", "c:9"]);
        match &c.steps[1] {
            PathStep::Edge {
                label,
                forward,
                properties,
                ..
            } => {
                assert_eq!(label.as_deref(), Some("Knows"));
                assert!(*forward);
                assert_eq!(properties, &vec![("since".to_string(), "2019".to_string())]);
            }
            other => panic!("{other:?}"),
        }
        match &c.steps[3] {
            PathStep::Edge { forward, .. } => assert!(!*forward, "c:9 → p:2 points back"),
            other => panic!("{other:?}"),
        }
        match &c.steps[0] {
            PathStep::Node { caption, label, .. } => {
                assert_eq!(caption, "Ann");
                assert_eq!(label.as_deref(), Some("Person"));
            }
            other => panic!("{other:?}"),
        }
        assert!(chains_for_row(&graph, 1).is_empty());
    }

    #[test]
    fn out_of_order_projection_is_walked() {
        let mut graph = g();
        graph.paths.push(GraphPath {
            nodes: vec!["p:2".into(), "p:1".into(), "c:9".into()],
            edges: vec!["k".into(), "w".into()],
            row: 3,
        });
        let c = &all_chains(&graph)[0];
        assert_eq!(c.node_ids(), vec!["p:1", "p:2", "c:9"]);
        assert_eq!(c.edge_ids(), vec!["k", "w"]);
        assert_eq!(c.row, 3);
    }

    #[test]
    fn unknown_elements_still_render() {
        let graph = g();
        let c = chain(
            &graph,
            &GraphPath {
                nodes: vec!["x:1".into()],
                edges: vec!["gone".into(), "gone2".into()],
                row: 0,
            },
        );
        assert_eq!(c.steps.len(), 3);
        assert!(matches!(&c.steps[0], PathStep::Node { caption, .. } if caption == "1"));
    }

    #[test]
    fn shortest_path_in_the_loaded_graph() {
        let graph = g();
        let c = shortest_between(&graph, "p:1", "c:9").unwrap();
        assert_eq!(c.node_ids(), vec!["p:1", "p:2", "c:9"]);
        assert!(shortest_between(&graph, "p:1", "nope").is_none());
        let same = shortest_between(&graph, "p:1", "p:1").unwrap();
        assert_eq!(same.steps.len(), 1);
    }
}
