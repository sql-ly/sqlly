//! Map a PostgreSQL plan of a `GRAPH_TABLE` query back to the pattern
//! (feature 18, PostgreSQL side).
//!
//! PostgreSQL rewrites `GRAPH_TABLE (g MATCH …)` into ordinary joins over
//! the element tables before planning. Observed on 19beta3:
//!
//! - One join tree per combination of element tables the labels allow; with
//!   more than one combination the trees sit under an `Append` (a UNION ALL),
//!   one child per combination.
//! - Each element becomes one scan of its table. The first scan of a table
//!   keeps the table name as its alias and later ones get `_1`, `_2`, …,
//!   numbered across the whole query in pattern order. So within a branch,
//!   pattern order matches alias-suffix order for scans of the same table.
//! - Join conditions can be rewritten through equivalence classes (a hash
//!   join between two edge tables on the shared vertex's key), so hops are
//!   mapped structurally: the join that implements "edge meets endpoint"
//!   is the lowest common ancestor of the two scans.
//!
//! [`map_plan`] assigns scans to pattern elements (edges first, then each
//! hop's endpoints through the edge table's source/destination tables),
//! finds each hop's joins, and reports estimated vs actual rows per hop.

use crate::plans::model::{ExecutionPlan, PlanNode};
use serde::{Deserialize, Serialize};
use sqlly_lang::graph::pattern::{EdgeDirection, GraphPattern, PathElement};
use sqlly_lang::graph::{PropertyGraph, TableRef, name_eq};
use std::collections::HashMap;

/// Which kind of pattern element a scan implements.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PatternElementKind {
    Vertex,
    Edge,
}

/// One pattern element, in source order (vertices and edges interleaved as
/// written; a repeated vertex variable is one element).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PatternElementRef {
    pub index: usize,
    pub kind: PatternElementKind,
    pub variable: Option<String>,
    /// Labels the pattern names (positive ones).
    pub labels: Vec<String>,
}

/// A scan node that implements a pattern element in one branch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElementScan {
    pub element: usize,
    pub node_id: i32,
    /// Element-table alias inside the graph (`person`, `knows`).
    pub element_table: String,
    /// The alias the plan uses (`person_1`).
    pub plan_alias: String,
}

/// One hop (edge with its endpoints) in one branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HopAnnotation {
    /// Index into `GraphPattern::hops()`.
    pub hop: usize,
    pub edge_element: usize,
    pub source_element: Option<usize>,
    pub destination_element: Option<usize>,
    pub edge_scan: Option<i32>,
    pub source_scan: Option<i32>,
    pub destination_scan: Option<i32>,
    /// Joins that attach the edge to its endpoints, bottom-up.
    pub joins: Vec<i32>,
    /// Rows out of the hop's top join (or the edge scan when no join was
    /// found), per execution.
    pub estimated_rows: Option<f64>,
    pub actual_rows: Option<f64>,
    /// `max(actual/estimate, estimate/actual)`, when both are known and
    /// non-zero.
    pub misestimate: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanBranch {
    /// Root node of this element-table combination (an `Append` child, or
    /// the plan root).
    pub root: i32,
    pub scans: Vec<ElementScan>,
    pub hops: Vec<HopAnnotation>,
}

/// How a join node relates to the pattern, for overlay labels.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinRole {
    pub node_id: i32,
    /// Hops whose elements meet at this join.
    pub hops: Vec<usize>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PgqPlanMapping {
    pub elements: Vec<PatternElementRef>,
    pub branches: Vec<PlanBranch>,
    pub joins: Vec<JoinRole>,
    /// Scans of graph tables no element claimed.
    pub unmatched_scans: Vec<i32>,
}

impl PgqPlanMapping {
    /// The pattern element a plan node scans, in any branch.
    pub fn element_for_node(&self, node_id: i32) -> Option<&PatternElementRef> {
        self.branches
            .iter()
            .flat_map(|b| &b.scans)
            .find(|s| s.node_id == node_id)
            .and_then(|s| self.elements.get(s.element))
    }

    /// Hops a plan node (scan or join) belongs to, in any branch.
    pub fn hops_for_node(&self, node_id: i32) -> Vec<usize> {
        let mut out: Vec<usize> = Vec::new();
        for b in &self.branches {
            for h in &b.hops {
                if h.edge_scan == Some(node_id) || h.joins.contains(&node_id) {
                    out.push(h.hop);
                }
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    /// The hop with the worst row misestimate, across branches (the first
    /// one on a tie).
    pub fn worst_hop(&self) -> Option<&HopAnnotation> {
        let mut best: Option<&HopAnnotation> = None;
        for h in self.branches.iter().flat_map(|b| &b.hops) {
            let Some(m) = h.misestimate else { continue };
            if best.and_then(|b| b.misestimate).is_none_or(|b| m > b) {
                best = Some(h);
            }
        }
        best
    }
}

fn is_join(n: &PlanNode) -> bool {
    let op = n.physical_op.as_str();
    op == "Nested Loop" || op == "Hash Join" || op == "Merge Join"
}

/// `person_12` → ("person", 12); `person` → ("person", 0).
fn alias_suffix(alias: &str, relation: &str) -> u32 {
    alias
        .strip_prefix(relation)
        .and_then(|rest| rest.strip_prefix('_'))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}

struct Tree<'a> {
    nodes: HashMap<i32, &'a PlanNode>,
    children: HashMap<i32, Vec<i32>>,
    parent: HashMap<i32, i32>,
    root: Option<i32>,
}

impl<'a> Tree<'a> {
    fn new(plan: &'a ExecutionPlan) -> Self {
        let nodes: HashMap<i32, &PlanNode> = plan.nodes.iter().map(|n| (n.id, n)).collect();
        let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
        let mut parent = HashMap::new();
        for e in &plan.edges {
            children.entry(e.from_node).or_default().push(e.to_node);
            parent.insert(e.to_node, e.from_node);
        }
        let root = plan
            .nodes
            .iter()
            .map(|n| n.id)
            .find(|id| !parent.contains_key(id));
        Tree {
            nodes,
            children,
            parent,
            root,
        }
    }

    fn preorder(&self, from: i32) -> Vec<i32> {
        let mut out = Vec::new();
        let mut stack = vec![from];
        while let Some(id) = stack.pop() {
            out.push(id);
            if let Some(c) = self.children.get(&id) {
                stack.extend(c.iter().rev());
            }
        }
        out
    }

    fn ancestors(&self, id: i32) -> Vec<i32> {
        let mut out = vec![id];
        let mut cur = id;
        while let Some(&p) = self.parent.get(&cur) {
            out.push(p);
            cur = p;
        }
        out
    }

    fn lca(&self, a: i32, b: i32) -> Option<i32> {
        let up = self.ancestors(a);
        self.ancestors(b).into_iter().find(|x| up.contains(x))
    }

    /// Nearest join at or above `id`.
    fn join_at_or_above(&self, id: i32) -> Option<i32> {
        self.ancestors(id)
            .into_iter()
            .find(|x| self.nodes.get(x).is_some_and(|n| is_join(n)))
    }

    fn depth(&self, id: i32) -> usize {
        self.ancestors(id).len()
    }
}

fn tables_match(t: &TableRef, relation: &str, schema: Option<&str>) -> bool {
    name_eq(&t.name, relation)
        && match (&t.schema, schema) {
            (Some(a), Some(b)) => name_eq(a, b),
            _ => true,
        }
}

/// Pattern elements in source order. A repeated variable is one element.
pub fn pattern_elements(pattern: &GraphPattern) -> Vec<PatternElementRef> {
    let mut out: Vec<PatternElementRef> = Vec::new();
    for p in &pattern.paths {
        for e in &p.elements {
            let (filler, kind) = match e {
                PathElement::Vertex(v) => (&v.filler, PatternElementKind::Vertex),
                PathElement::Edge(ed) => (&ed.filler, PatternElementKind::Edge),
                PathElement::Group(_) => continue,
            };
            let variable = filler.variable.as_ref().map(|v| v.name.clone());
            if let Some(var) = &variable
                && out
                    .iter()
                    .any(|o| o.variable.as_deref().is_some_and(|x| name_eq(x, var)))
            {
                continue;
            }
            let labels = filler
                .label_expr()
                .map(|l| l.positive_names().into_iter().map(str::to_string).collect())
                .unwrap_or_default();
            out.push(PatternElementRef {
                index: out.len(),
                kind,
                variable,
                labels,
            });
        }
    }
    out
}

/// Element index of a vertex/edge pattern, by variable or by position.
fn element_index_of(
    elements: &[PatternElementRef],
    pattern: &GraphPattern,
    span_start: usize,
) -> Option<usize> {
    // Walk again in the same order to find the element whose span starts at
    // `span_start`.
    let mut idx = 0usize;
    for p in &pattern.paths {
        for e in &p.elements {
            let filler = match e {
                PathElement::Vertex(v) => &v.filler,
                PathElement::Edge(ed) => &ed.filler,
                PathElement::Group(_) => continue,
            };
            let var = filler.variable.as_ref().map(|v| v.name.as_str());
            let existing = var.and_then(|v| {
                elements[..idx.min(elements.len())]
                    .iter()
                    .position(|o| o.variable.as_deref().is_some_and(|x| name_eq(x, v)))
            });
            let this = match existing {
                Some(i) => i,
                None => {
                    let i = idx;
                    idx += 1;
                    i
                }
            };
            if e.span().start == span_start {
                return Some(this);
            }
        }
    }
    None
}

/// Map `plan` (any PostgreSQL plan of one `GRAPH_TABLE` statement) onto
/// `pattern` over `graph`.
pub fn map_plan(
    plan: &ExecutionPlan,
    pattern: &GraphPattern,
    graph: &PropertyGraph,
) -> PgqPlanMapping {
    let tree = Tree::new(plan);
    let elements = pattern_elements(pattern);
    let mut mapping = PgqPlanMapping {
        elements: elements.clone(),
        ..PgqPlanMapping::default()
    };
    let Some(root) = tree.root else {
        return mapping;
    };

    let is_graph_scan = |n: &PlanNode| {
        n.relation.as_deref().is_some_and(|rel| {
            graph
                .vertex_tables
                .iter()
                .map(|v| &v.table)
                .chain(graph.edge_tables.iter().map(|e| &e.table))
                .any(|t| tables_match(t, rel, n.schema.as_deref()))
        })
    };
    let graph_scans_under = |id: i32| -> Vec<i32> {
        tree.preorder(id)
            .into_iter()
            .filter(|x| tree.nodes.get(x).is_some_and(|n| is_graph_scan(n)))
            .collect()
    };

    // Branches: the children of the first Append (pre-order) whose children
    // each hold graph scans, else the whole plan.
    let mut branch_roots = vec![root];
    for id in tree.preorder(root) {
        let Some(n) = tree.nodes.get(&id) else {
            continue;
        };
        if n.physical_op != "Append" {
            continue;
        }
        let kids = tree.children.get(&id).cloned().unwrap_or_default();
        if kids.len() >= 2 && kids.iter().all(|k| !graph_scans_under(*k).is_empty()) {
            branch_roots = kids;
            break;
        }
    }

    let hops = pattern.hops();
    let mut claimed_all: Vec<i32> = Vec::new();
    for broot in branch_roots {
        let scans = graph_scans_under(broot);
        let mut taken: Vec<i32> = Vec::new();
        let mut assigned: HashMap<usize, ElementScan> = HashMap::new();

        let candidates_for = |el: &PatternElementRef| -> Vec<(String, TableRef)> {
            match el.kind {
                PatternElementKind::Vertex => graph
                    .vertex_tables
                    .iter()
                    .filter(|v| {
                        el.labels.is_empty()
                            || v.labels
                                .iter()
                                .any(|l| el.labels.iter().any(|w| name_eq(w, &l.name)))
                    })
                    .map(|v| (v.alias.clone(), v.table.clone()))
                    .collect(),
                PatternElementKind::Edge => graph
                    .edge_tables
                    .iter()
                    .filter(|e| {
                        el.labels.is_empty()
                            || e.labels
                                .iter()
                                .any(|l| el.labels.iter().any(|w| name_eq(w, &l.name)))
                    })
                    .map(|e| (e.alias.clone(), e.table.clone()))
                    .collect(),
            }
        };
        // Pick the unclaimed scan of one of `cands` with the lowest alias
        // suffix (pattern order), plan order breaking ties.
        let pick = |cands: &[(String, TableRef)], taken: &[i32]| -> Option<(i32, String)> {
            let mut best: Option<(u32, usize, i32, String)> = None;
            for (pos, id) in scans.iter().enumerate() {
                if taken.contains(id) {
                    continue;
                }
                let n = tree.nodes[id];
                let rel = n.relation.as_deref().unwrap_or_default();
                let Some((alias, _)) = cands
                    .iter()
                    .find(|(_, t)| tables_match(t, rel, n.schema.as_deref()))
                else {
                    continue;
                };
                let plan_alias = n.alias.clone().unwrap_or_else(|| rel.to_string());
                let key = (alias_suffix(&plan_alias, rel), pos);
                if best.as_ref().is_none_or(|b| (b.0, b.1) > key) {
                    best = Some((key.0, key.1, *id, alias.clone()));
                }
            }
            best.map(|b| (b.2, b.3))
        };
        let plan_alias_of = |id: i32| {
            let n = tree.nodes[&id];
            n.alias
                .clone()
                .or_else(|| n.relation.clone())
                .unwrap_or_default()
        };

        // Edges first: their tables are the most specific.
        for el in elements
            .iter()
            .filter(|e| e.kind == PatternElementKind::Edge)
        {
            if let Some((id, alias)) = pick(&candidates_for(el), &taken) {
                taken.push(id);
                assigned.insert(
                    el.index,
                    ElementScan {
                        element: el.index,
                        node_id: id,
                        element_table: alias,
                        plan_alias: plan_alias_of(id),
                    },
                );
            }
        }
        // Then vertices, narrowed by the edge tables they hang off.
        for el in elements
            .iter()
            .filter(|e| e.kind == PatternElementKind::Vertex)
        {
            let mut cands = candidates_for(el);
            let mut narrowed: Option<Vec<String>> = None;
            for h in &hops {
                let Some(edge_el) = element_index_of(&elements, pattern, h.edge.span.start) else {
                    continue;
                };
                let Some(edge_scan) = assigned.get(&edge_el) else {
                    continue;
                };
                let Some(et) = graph.edge(&edge_scan.element_table) else {
                    continue;
                };
                let (src, dst) = h.oriented();
                for (side, is_source) in [(src, true), (dst, false)] {
                    let Some(v) = side else { continue };
                    if element_index_of(&elements, pattern, v.span.start) != Some(el.index) {
                        continue;
                    }
                    let allowed: Vec<String> = et
                        .connections
                        .iter()
                        .flat_map(|c| {
                            if h.edge.direction == EdgeDirection::Any {
                                vec![c.source.vertex.clone(), c.destination.vertex.clone()]
                            } else if is_source {
                                vec![c.source.vertex.clone()]
                            } else {
                                vec![c.destination.vertex.clone()]
                            }
                        })
                        .collect();
                    narrowed = Some(match narrowed.take() {
                        None => allowed,
                        Some(prev) => prev
                            .into_iter()
                            .filter(|a| allowed.iter().any(|b| name_eq(a, b)))
                            .collect(),
                    });
                }
            }
            if let Some(n) = &narrowed {
                let filtered: Vec<_> = cands
                    .iter()
                    .filter(|(alias, _)| n.iter().any(|x| name_eq(x, alias)))
                    .cloned()
                    .collect();
                if !filtered.is_empty() {
                    cands = filtered;
                }
            }
            if let Some((id, alias)) = pick(&cands, &taken) {
                taken.push(id);
                assigned.insert(
                    el.index,
                    ElementScan {
                        element: el.index,
                        node_id: id,
                        element_table: alias,
                        plan_alias: plan_alias_of(id),
                    },
                );
            }
        }

        let mut branch_hops = Vec::new();
        for (hi, h) in hops.iter().enumerate() {
            let Some(edge_el) = element_index_of(&elements, pattern, h.edge.span.start) else {
                continue;
            };
            let (src, dst) = h.oriented();
            let source_element =
                src.and_then(|v| element_index_of(&elements, pattern, v.span.start));
            let destination_element =
                dst.and_then(|v| element_index_of(&elements, pattern, v.span.start));
            let scan_of = |e: Option<usize>| e.and_then(|i| assigned.get(&i)).map(|s| s.node_id);
            let edge_scan = scan_of(Some(edge_el));
            let source_scan = scan_of(source_element);
            let destination_scan = scan_of(destination_element);
            let mut joins: Vec<i32> = Vec::new();
            if let Some(es) = edge_scan {
                for vs in [source_scan, destination_scan].into_iter().flatten() {
                    if let Some(j) = tree.lca(es, vs).and_then(|x| tree.join_at_or_above(x))
                        && !joins.contains(&j)
                    {
                        joins.push(j);
                    }
                }
            }
            joins.sort_by_key(|j| std::cmp::Reverse(tree.depth(*j)));
            let top = joins.last().copied().or(edge_scan);
            let top_node = top.and_then(|t| tree.nodes.get(&t));
            let estimated_rows = top_node.map(|n| n.estimated_rows);
            let actual_rows = top_node.and_then(|n| n.actual_rows_per_loop());
            let misestimate = match (estimated_rows, actual_rows) {
                (Some(e), Some(a)) if e > 0.0 && a > 0.0 => Some((a / e).max(e / a)),
                _ => None,
            };
            branch_hops.push(HopAnnotation {
                hop: hi,
                edge_element: edge_el,
                source_element,
                destination_element,
                edge_scan,
                source_scan,
                destination_scan,
                joins,
                estimated_rows,
                actual_rows,
                misestimate,
            });
        }

        // Join roles: hops with elements on both sides of a join; a join of
        // two edges (through a shared vertex's key) serves both hops.
        let element_of_scan: HashMap<i32, usize> =
            assigned.values().map(|s| (s.node_id, s.element)).collect();
        for id in tree.preorder(broot) {
            if !tree.nodes.get(&id).is_some_and(|n| is_join(n)) {
                continue;
            }
            let kids = tree.children.get(&id).cloned().unwrap_or_default();
            let sides: Vec<Vec<usize>> = kids
                .iter()
                .map(|k| {
                    tree.preorder(*k)
                        .into_iter()
                        .filter_map(|x| element_of_scan.get(&x).copied())
                        .collect()
                })
                .collect();
            if sides.len() < 2 {
                continue;
            }
            let hop_elements = |h: &HopAnnotation| {
                [
                    Some(h.edge_element),
                    h.source_element,
                    h.destination_element,
                ]
                .into_iter()
                .flatten()
                .collect::<Vec<_>>()
            };
            let mut hops_here: Vec<usize> = branch_hops
                .iter()
                .filter(|h| {
                    let els = hop_elements(h);
                    sides
                        .iter()
                        .filter(|side| side.iter().any(|e| els.contains(e)))
                        .count()
                        >= 2
                })
                .map(|h| h.hop)
                .collect();
            if hops_here.is_empty() {
                hops_here = branch_hops
                    .iter()
                    .filter(|h| sides.iter().any(|s| s.contains(&h.edge_element)))
                    .map(|h| h.hop)
                    .collect();
            }
            if !hops_here.is_empty() {
                mapping.joins.push(JoinRole {
                    node_id: id,
                    hops: hops_here,
                });
            }
        }

        let mut scans_sorted: Vec<ElementScan> = assigned.into_values().collect();
        scans_sorted.sort_by_key(|s| s.element);
        claimed_all.extend(scans_sorted.iter().map(|s| s.node_id));
        mapping.branches.push(PlanBranch {
            root: broot,
            scans: scans_sorted,
            hops: branch_hops,
        });
    }
    mapping.unmatched_scans = graph_scans_under(root)
        .into_iter()
        .filter(|id| !claimed_all.contains(id))
        .collect();
    mapping
}
