//! SQL Server showplan → MATCH hops (feature 18).
//!
//! A MATCH compiles to ordinary joins on hidden graph columns: hop
//! `p1-(f)->p2` becomes `p1.graph_id = f.from_id` and `f.to_id = p2.graph_id`
//! (or, when the optimizer drops an unused middle node, `f.to_id = l.from_id`
//! straight to the next edge). SHORTEST_PATH becomes a recursion over
//! `rec_<hex>` work tables. This maps each plan operator back to the hop it
//! implements, so the plan viewer can label operators "hop 2" and the hop
//! list can show rows per hop, and flags edge tables read by a full scan,
//! which is where the edge index advisor (feature 19) helps.
//!
//! Pure: reads the parsed [`ExecutionPlan`] and its statement text.

use super::indexes::graph_column;
use super::lex::{Tok, lex};
use super::resolve::match_hops;
use super::statement::query_blocks;
use crate::graph::sqlgen::{ExistingIndex, GraphSqlGen, IndexAdvice};
use crate::plans::{ExecutionPlan, PlanNode};
use serde::Serialize;
use sqlly_lang::graph::{PropertyGraph, name_eq};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum HopRole {
    /// Reads the edge table.
    ReadEdge,
    /// Joins the edge's `$from_id` to its source.
    JoinSource,
    /// Joins the edge's `$to_id` to its target.
    JoinTarget,
    /// Works on SHORTEST_PATH's recursion tables for this hop.
    Recursion,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HopOperator {
    pub node_id: i32,
    pub role: HopRole,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct HopAnnotation {
    /// 1-based hop number in source order.
    pub number: usize,
    /// `p1-(f)->p2` as written (aliases only).
    pub label: String,
    pub edge: String,
    pub from: Option<String>,
    pub to: Option<String>,
    pub recursive: bool,
    pub operators: Vec<HopOperator>,
    /// Rows out of the operator that completes the hop.
    pub estimated_rows: Option<f64>,
    pub actual_rows: Option<f64>,
    /// Plan node that reads the whole edge table (Table Scan / Clustered
    /// Index Scan with no seek), if any.
    pub edge_scan: Option<i32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct PlanHopMap {
    pub hops: Vec<HopAnnotation>,
    /// Plan node id → hop numbers it belongs to (for operator badges).
    pub node_hops: Vec<(i32, Vec<usize>)>,
    /// Plan node id → MATCH node alias it reads.
    pub node_reads: Vec<(i32, String)>,
    /// Hop number with the most rows (actual when known, else estimated).
    pub heaviest: Option<usize>,
}

impl PlanHopMap {
    pub fn hops_for_node(&self, id: i32) -> &[usize] {
        self.node_hops
            .iter()
            .find(|(n, _)| *n == id)
            .map_or(&[], |(_, h)| h.as_slice())
    }
}

/// `(qualifier, pseudo-column)` references in a predicate, e.g.
/// `[GraphDemo].[dbo].[friendOf].[from_id_X] as [f].[from_id_X]` →
/// `("f", "$from_id")`; `f.to_id_X = l.from_id_Y` → both.
fn graph_refs(text: &str) -> Vec<(String, &'static str)> {
    let toks = lex(text);
    let mut out = Vec::new();
    let mut i = 0;
    while i < toks.len() {
        if !toks[i].is_ident() {
            i += 1;
            continue;
        }
        // Read a dotted chain.
        let mut parts: Vec<&Tok> = vec![&toks[i]];
        let mut j = i + 1;
        while j + 1 < toks.len() && toks[j].is_punct(b'.') && toks[j + 1].is_ident() {
            parts.push(&toks[j + 1]);
            j += 2;
        }
        // `… as [alias].[col]` restates the same column under its alias.
        if toks.get(j).is_some_and(|t| t.is_word(text, "as")) {
            i = j + 1;
            continue;
        }
        if parts.len() >= 2 {
            let col = parts[parts.len() - 1].ident(text);
            let qual = parts[parts.len() - 2].ident(text);
            if let Some(p) = graph_column(&col) {
                out.push((qual, p));
            }
        }
        i = j;
    }
    out
}

fn predicates(n: &PlanNode) -> String {
    [&n.join_predicate, &n.index_cond, &n.filter]
        .iter()
        .filter_map(|p| p.as_deref())
        .collect::<Vec<_>>()
        .join(" AND ")
}

fn is_full_scan(n: &PlanNode) -> bool {
    let op = n.physical_op.to_ascii_lowercase();
    (op == "table scan" || op == "clustered index scan" || op == "index scan")
        && n.index_cond.is_none()
}

/// Map `plan`'s operators to the MATCH hops of its statement.
pub fn annotate_plan(plan: &ExecutionPlan) -> PlanHopMap {
    annotate_plan_with_sql(plan, &plan.statement_text)
}

pub fn annotate_plan_with_sql(plan: &ExecutionPlan, sql: &str) -> PlanHopMap {
    let blocks = query_blocks(sql);
    let Some(block) = blocks.iter().find(|b| !b.matches.is_empty()) else {
        return PlanHopMap::default();
    };
    let hops = match_hops(block);
    let mut map = PlanHopMap::default();
    let edge_aliases: Vec<String> = hops.iter().filter_map(|h| h.edge.clone()).collect();
    let mut annotations: Vec<HopAnnotation> = hops
        .iter()
        .enumerate()
        .filter_map(|(i, h)| {
            let edge = h.edge.clone()?;
            let arrow = |a: &Option<String>| a.clone().unwrap_or_default();
            let label = if h.from == h.source {
                format!("{}-({edge})->{}", arrow(&h.source), arrow(&h.destination))
            } else {
                format!("{}<-({edge})-{}", arrow(&h.source), arrow(&h.destination))
            };
            Some(HopAnnotation {
                number: i + 1,
                label,
                edge,
                from: h.from.clone(),
                to: h.to.clone(),
                recursive: h.recursive,
                operators: Vec::new(),
                estimated_rows: None,
                actual_rows: None,
                edge_scan: None,
            })
        })
        .collect();
    // Which hops touch a node alias (to recognise edge-to-edge joins when the
    // optimizer removed the node in between).
    let edges_at = |node: &str| -> Vec<&str> {
        annotations
            .iter()
            .filter(|a| {
                a.from.as_deref().is_some_and(|f| name_eq(f, node))
                    || a.to.as_deref().is_some_and(|t| name_eq(t, node))
            })
            .map(|a| a.edge.as_str())
            .collect::<Vec<_>>()
    };
    let mut assignments: Vec<(usize, HopOperator)> = Vec::new();
    for n in &plan.nodes {
        let text = predicates(n);
        let refs = graph_refs(&text);
        let has = |q: &str, c: &str| refs.iter().any(|(rq, rc)| name_eq(rq, q) && *rc == c);
        // SHORTEST_PATH's work tables are `rec_<hex>[_Results|_Total|…]`.
        let rec = text.to_ascii_lowercase().contains("[rec_");
        for (ai, a) in annotations.iter().enumerate() {
            let e = a.edge.as_str();
            if n.alias.as_deref().is_some_and(|x| name_eq(x, e)) {
                assignments.push((
                    ai,
                    HopOperator {
                        node_id: n.id,
                        role: HopRole::ReadEdge,
                    },
                ));
            }
            let joins_end = |end: Option<&str>, col: &str| {
                has(e, col)
                    && (end.is_some_and(|v| has(v, "$graph_id") || has(v, "$node_id"))
                        || end.is_some_and(|v| {
                            edges_at(v).iter().any(|other| {
                                !name_eq(other, e)
                                    && (has(other, "$from_id") || has(other, "$to_id"))
                            })
                        })
                        || (a.recursive && rec))
            };
            if joins_end(a.from.as_deref(), "$from_id") {
                assignments.push((
                    ai,
                    HopOperator {
                        node_id: n.id,
                        role: HopRole::JoinSource,
                    },
                ));
            }
            if joins_end(a.to.as_deref(), "$to_id") {
                assignments.push((
                    ai,
                    HopOperator {
                        node_id: n.id,
                        role: HopRole::JoinTarget,
                    },
                ));
            }
            if a.recursive && rec && !has(e, "$from_id") && !has(e, "$to_id") {
                // Recursion bookkeeping on the work tables.
                let touches_path_node = a.to.as_deref().is_some_and(|t| has(t, "$graph_id"));
                if touches_path_node {
                    assignments.push((
                        ai,
                        HopOperator {
                            node_id: n.id,
                            role: HopRole::Recursion,
                        },
                    ));
                }
            }
        }
        if let Some(alias) = &n.alias
            && !edge_aliases.iter().any(|e| name_eq(e, alias))
            && block.item(alias).is_some()
        {
            map.node_reads.push((n.id, alias.clone()));
        }
    }
    for (ai, op) in assignments {
        let a = &mut annotations[ai];
        if !a.operators.contains(&op) {
            a.operators.push(op);
        }
    }
    let node = |id: i32| plan.nodes.iter().find(|n| n.id == id);
    for a in &mut annotations {
        // The completing join: the target join, else the source join.
        let done = a
            .operators
            .iter()
            .filter(|o| o.role == HopRole::JoinTarget)
            .chain(a.operators.iter().filter(|o| o.role == HopRole::JoinSource))
            .find_map(|o| node(o.node_id));
        if let Some(n) = done {
            a.estimated_rows = Some(n.estimated_rows);
            a.actual_rows = n.actual_rows_total();
        }
        a.edge_scan = a
            .operators
            .iter()
            .filter(|o| o.role == HopRole::ReadEdge)
            .filter_map(|o| node(o.node_id))
            .find(|n| is_full_scan(n))
            .map(|n| n.id);
    }
    for a in &annotations {
        for o in &a.operators {
            match map.node_hops.iter_mut().find(|(n, _)| *n == o.node_id) {
                Some((_, hs)) => {
                    if !hs.contains(&a.number) {
                        hs.push(a.number);
                    }
                }
                None => map.node_hops.push((o.node_id, vec![a.number])),
            }
        }
    }
    map.heaviest = annotations
        .iter()
        .filter_map(|a| a.actual_rows.or(a.estimated_rows).map(|r| (a.number, r)))
        .max_by(|x, y| x.1.total_cmp(&y.1))
        .map(|(n, _)| n);
    map.hops = annotations;
    map
}

/// Index advice for the edge tables the plan scans (feature 18 → 19).
pub fn advice_for_scanned_edges(
    map: &PlanHopMap,
    sql: &str,
    graph: &PropertyGraph,
    existing: &[ExistingIndex],
) -> Vec<IndexAdvice> {
    let blocks = query_blocks(sql);
    let Some(block) = blocks.iter().find(|b| !b.matches.is_empty()) else {
        return Vec::new();
    };
    let scanned: Vec<String> = map
        .hops
        .iter()
        .filter(|h| h.edge_scan.is_some())
        .filter_map(|h| block.item(&h.edge).map(|i| i.table.name.clone()))
        .collect();
    super::SqlServerGraph
        .index_advice(graph, existing)
        .into_iter()
        .filter(|a| scanned.iter().any(|t| name_eq(t, &a.table.name)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::engines::sqlserver::fixture::demo_graph;
    use crate::plans::parse_showplan_xml_multi;

    fn fixture(name: &str) -> ExecutionPlan {
        let path = format!(
            "{}/src/graph/engines/sqlserver/fixtures/{name}.showplan.xml",
            env!("CARGO_MANIFEST_DIR")
        );
        let xml = std::fs::read_to_string(path).expect("fixture");
        parse_showplan_xml_multi(&xml)
            .expect("plan parses")
            .remove(0)
    }

    #[test]
    fn two_hop_match_maps_joins_to_hops() {
        // SQL Server 2022 estimated plan for
        // MATCH(p1-(f)->p2-(l)->c) AND p1.id = 1; p2 is optimized away and
        // f.to_id joins l.from_id directly.
        let plan = fixture("match_two_hops");
        let map = annotate_plan(&plan);
        assert_eq!(map.hops.len(), 2);
        let h1 = &map.hops[0];
        assert_eq!(h1.label, "p1-(f)->p2");
        let roles = |h: &HopAnnotation| {
            h.operators
                .iter()
                .map(|o| (o.node_id, o.role))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            roles(h1),
            vec![
                (1, HopRole::JoinTarget),
                (2, HopRole::JoinSource),
                (4, HopRole::ReadEdge)
            ]
        );
        let h2 = &map.hops[1];
        assert_eq!(h2.label, "p2-(l)->c");
        assert_eq!(
            roles(h2),
            vec![
                (0, HopRole::JoinTarget),
                (1, HopRole::JoinSource),
                (5, HopRole::ReadEdge)
            ]
        );
        // Both edge tables are heap scans: the advisor's cue.
        assert_eq!(h1.edge_scan, Some(4));
        assert_eq!(h2.edge_scan, Some(5));
        assert_eq!(map.hops_for_node(1), &[1, 2]);
        assert!(map.node_reads.contains(&(3, "p1".to_string())));
        assert!(map.node_reads.contains(&(6, "c".to_string())));
        assert_eq!(h1.estimated_rows, Some(1.4));
        let advice = advice_for_scanned_edges(&map, &plan.statement_text, &demo_graph(), &[]);
        let tables: Vec<&str> = advice.iter().map(|a| a.table.name.as_str()).collect();
        assert_eq!(tables, vec!["friendOf", "friendOf", "livesIn", "livesIn"]);
    }

    #[test]
    fn shortest_path_recursion_is_one_recursive_hop() {
        let plan = fixture("shortest_path");
        let map = annotate_plan(&plan);
        assert_eq!(map.hops.len(), 1);
        let h = &map.hops[0];
        assert!(h.recursive);
        assert_eq!(h.label, "p1-(f)->p2");
        let reads: Vec<i32> = h
            .operators
            .iter()
            .filter(|o| o.role == HopRole::ReadEdge)
            .map(|o| o.node_id)
            .collect();
        assert_eq!(reads, vec![16, 31]);
        assert!(
            h.operators
                .iter()
                .any(|o| o.node_id == 17 && o.role == HopRole::JoinSource),
            "{:?}",
            h.operators
        );
        assert!(
            h.operators
                .iter()
                .any(|o| o.node_id == 27 && o.role == HopRole::JoinSource),
            "{:?}",
            h.operators
        );
        assert!(h.edge_scan.is_some());
    }

    #[test]
    fn plans_without_match_have_no_hops() {
        let plan = ExecutionPlan {
            statement_text: "SELECT 1".into(),
            ..Default::default()
        };
        assert!(annotate_plan(&plan).hops.is_empty());
    }

    #[test]
    fn graph_refs_reads_both_predicate_forms() {
        let refs = graph_refs(
            "[GraphDemo].[dbo].[friendOf].[to_id_7A] as [f].[to_id_7A]=[GraphDemo].[dbo].[City].[graph_id_F6] as [c].[graph_id_F6]",
        );
        assert_eq!(
            refs,
            vec![("f".to_string(), "$to_id"), ("c".to_string(), "$graph_id")]
        );
        let refs = graph_refs("f.to_id_7A = l.from_id_F0");
        assert_eq!(
            refs,
            vec![("f".to_string(), "$to_id"), ("l".to_string(), "$from_id")]
        );
    }
}
