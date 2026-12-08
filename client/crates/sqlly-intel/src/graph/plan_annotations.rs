//! Plan annotations for graph queries.
//!
//! Features: 18. Owner: see `docs/graph/ownership.md`.
//!
//! A graph pattern runs as ordinary table reads and joins, so a plan for
//! `(a IS Person)-[k IS Knows]->(b IS Person)` shows three reads and two
//! joins with no hint of which is which. This module maps them back:
//!
//! 1. Every pattern element becomes a *slot*: one per named variable (a
//!    variable used twice is one vertex) or per anonymous element. Each
//!    slot gets candidate tables from its labels through the
//!    [`PropertyGraph`] (edge slots without labels are narrowed to edge
//!    tables that connect their neighbours' tables). Without a graph model
//!    the labels are taken as table names, which is how SQL Server, Apache
//!    AGE and default SQL/PGQ labels work.
//! 2. Every plan node that reads a relation is matched to a slot: by alias
//!    first (SQL Server plans print the `MATCH` aliases), then by table.
//!    When one table backs several slots (`Person` on both ends of `Knows`)
//!    the assignment that joins each hop's reads lowest in the tree wins.
//! 3. Each hop's joins are the lowest common join ancestors of its edge read
//!    and its endpoint reads; the higher of the two *completes* the hop and
//!    supplies the hop's estimated and actual rows.
//!
//! [`annotate_statement`] finds the pattern in the statement text itself
//! (`GRAPH_TABLE`, AGE `cypher()`, SQL Server `MATCH`). Everything is pure;
//! the overlay lives in the app's `graph/plan_overlay.rs`.

use super::index_advisor::PlanEvidence;
use crate::plans::glossary::{OperatorCategory, operator_info_for};
use crate::plans::model::{ExecutionPlan, PlanNode};
use crate::plans::plan_engine;
use serde::{Deserialize, Serialize};
use sqlly_lang::graph::locate::{
    find_age_cypher_calls, find_graph_table_calls, find_sqlserver_match_calls,
    parse_first_cypher_match, parse_sqlserver_call,
};
use sqlly_lang::graph::pattern::{
    EdgeDirection, EdgePattern, ElementFiller, GraphPattern, PathElement, VertexPattern,
};
use sqlly_lang::graph::{PropertyGraph, TableRef, name_eq};
use std::collections::HashMap;

/// Where the annotated pattern came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PatternSource {
    GraphTable,
    AgeCypher,
    SqlServerMatch,
    /// Passed in by the caller.
    Given,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SlotKind {
    Vertex,
    Edge,
}

/// How a plan node reads its table.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AccessKind {
    /// The whole table or a whole index.
    FullScan,
    /// Part of an index by a search condition.
    IndexSeek,
    /// Fetching rows by key after an index found them.
    Lookup,
    Other,
}

impl AccessKind {
    pub fn key(self) -> &'static str {
        match self {
            AccessKind::FullScan => "full_scan",
            AccessKind::IndexSeek => "index_seek",
            AccessKind::Lookup => "lookup",
            AccessKind::Other => "other",
        }
    }
}

/// One pattern variable (or anonymous element) and the plan reads that
/// serve it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlotMapping {
    pub kind: SlotKind,
    pub variable: Option<String>,
    pub labels: Vec<String>,
    /// Candidate table names (unqualified).
    pub tables: Vec<String>,
    /// Plan node ids reading for this slot, in plan order.
    pub reads: Vec<i32>,
    pub access: Option<AccessKind>,
}

/// Something about a hop worth flagging.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HopFlag {
    /// The edge table is read in full for this hop.
    EdgeFullScan,
    /// Actual rows differ from the estimate by at least 10x either way.
    /// `factor` is actual / estimated.
    Misestimate { factor: f64 },
    /// No plan read could be tied to the hop's edge.
    EdgeNotFound,
    /// The hop's tables appear more often than the pattern explains, so the
    /// mapping is a best guess.
    Ambiguous,
}

impl HopFlag {
    pub fn key(&self) -> &'static str {
        match self {
            HopFlag::EdgeFullScan => "edge_full_scan",
            HopFlag::Misestimate { .. } => "misestimate",
            HopFlag::EdgeNotFound => "edge_not_found",
            HopFlag::Ambiguous => "ambiguous",
        }
    }
}

/// One edge pattern with its neighbours, mapped onto the plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HopAnnotation {
    /// 1-based, in pattern order.
    pub number: usize,
    /// Compact pattern text, `(a:Person)-[k:Knows]->(b:Person)`.
    pub text: String,
    pub source_slot: Option<usize>,
    pub edge_slot: usize,
    pub destination_slot: Option<usize>,
    pub edge_label: Option<String>,
    /// Inside a quantifier (`->{1,3}`, `*1..3`, `SHORTEST_PATH(…+)`).
    pub quantified: bool,
    pub edge_reads: Vec<i32>,
    /// Join nodes that implement the hop, lowest first.
    pub joins: Vec<i32>,
    /// The node whose output is the hop's result: the highest join, or the
    /// edge read when no join was found.
    pub completing_node: Option<i32>,
    /// Physical operator of the completing node.
    pub operator: Option<String>,
    pub estimated_rows: Option<f64>,
    pub actual_rows: Option<f64>,
    pub edge_access: Option<AccessKind>,
    pub flags: Vec<HopFlag>,
}

impl HopAnnotation {
    /// `actual / estimated` per execution, when both are known.
    pub fn estimate_factor(&self) -> Option<f64> {
        let (e, a) = (self.estimated_rows?, self.actual_rows?);
        Some(a.max(1.0) / e.max(1.0))
    }
}

/// What a plan node does for the pattern, for badges on the plan views.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NodeRole {
    /// Completes hop `hop` (1-based).
    CompletesHop { hop: usize },
    /// A lower join that belongs to hop `hop`.
    HopJoin { hop: usize },
    /// Reads the edge table of hop `hop`.
    EdgeRead { hop: usize },
    /// Reads the vertex table of a pattern variable.
    VertexRead { slot: usize },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlanGraphAnnotations {
    pub source: PatternSource,
    pub slots: Vec<SlotMapping>,
    pub hops: Vec<HopAnnotation>,
    /// Relation reads no slot claimed.
    pub unmatched_reads: Vec<i32>,
}

impl PlanGraphAnnotations {
    /// True when at least one hop was tied to a plan read.
    pub fn has_mapping(&self) -> bool {
        self.hops.iter().any(|h| !h.edge_reads.is_empty())
    }

    /// The hop a plan node belongs to (completing node, joins or edge read).
    pub fn hop_for_node(&self, node: i32) -> Option<&HopAnnotation> {
        self.hops.iter().find(|h| {
            h.completing_node == Some(node)
                || h.joins.contains(&node)
                || h.edge_reads.contains(&node)
        })
    }

    /// Every node's role, completing joins first.
    pub fn node_roles(&self) -> Vec<(i32, NodeRole)> {
        let mut out: Vec<(i32, NodeRole)> = Vec::new();
        let mut push = |id: i32, role: NodeRole| {
            if !out.iter().any(|(n, _)| *n == id) {
                out.push((id, role));
            }
        };
        for h in &self.hops {
            if let Some(c) = h.completing_node
                && !h.edge_reads.contains(&c)
            {
                push(c, NodeRole::CompletesHop { hop: h.number });
            }
        }
        for h in &self.hops {
            for j in &h.joins {
                push(*j, NodeRole::HopJoin { hop: h.number });
            }
            for r in &h.edge_reads {
                push(*r, NodeRole::EdgeRead { hop: h.number });
            }
        }
        for (i, s) in self.slots.iter().enumerate() {
            if s.kind == SlotKind::Vertex {
                for r in &s.reads {
                    push(*r, NodeRole::VertexRead { slot: i });
                }
            }
        }
        out
    }

    /// Edge-table reads as index-advisor evidence (feature 19).
    pub fn index_evidence(&self, plan: &ExecutionPlan) -> Vec<PlanEvidence> {
        let mut out = Vec::new();
        for h in &self.hops {
            for id in &h.edge_reads {
                let Some(node) = plan.nodes.iter().find(|n| n.id == *id) else {
                    continue;
                };
                let Some(rel) = &node.relation else {
                    continue;
                };
                out.push(PlanEvidence {
                    table: TableRef {
                        schema: node.schema.clone(),
                        name: bare(rel).to_string(),
                    },
                    full_scan: access_kind(plan, node) == AccessKind::FullScan,
                    rows: node
                        .rows_read
                        .or(node.actual_rows_total())
                        .or(Some(node.estimated_rows)),
                    hop: Some(h.number),
                });
            }
        }
        out
    }
}

/// Strip identifier quotes and any qualification: `[dbo].[Person]` and
/// `"social"."Person"` read as `Person`.
fn bare(name: &str) -> &str {
    let last = name.rsplit('.').next().unwrap_or(name).trim();
    last.trim_matches(|c| matches!(c, '[' | ']' | '"' | '`'))
}

fn category(plan: &ExecutionPlan, node: &PlanNode) -> OperatorCategory {
    operator_info_for(plan_engine(plan), node).category
}

fn access_kind(plan: &ExecutionPlan, node: &PlanNode) -> AccessKind {
    match category(plan, node) {
        OperatorCategory::Scan => AccessKind::FullScan,
        OperatorCategory::Seek => AccessKind::IndexSeek,
        OperatorCategory::Lookup => AccessKind::Lookup,
        _ => {
            // Glossary misses: read the operator text.
            let op = format!("{} {}", node.physical_op, node.logical_op).to_ascii_lowercase();
            if op.contains("seek") || op.contains("index") && node.index_cond.is_some() {
                AccessKind::IndexSeek
            } else if op.contains("scan") || op.contains("full") {
                AccessKind::FullScan
            } else {
                AccessKind::Other
            }
        }
    }
}

// ---- plan tree --------------------------------------------------------------

struct Tree {
    parent: HashMap<i32, i32>,
    depth: HashMap<i32, usize>,
    order: HashMap<i32, usize>,
}

impl Tree {
    fn new(plan: &ExecutionPlan) -> Self {
        let mut parent = HashMap::new();
        for e in &plan.edges {
            // First parent wins; a malformed plan with two parents or a
            // cycle must not loop below.
            if e.from_node != e.to_node {
                parent.entry(e.to_node).or_insert(e.from_node);
            }
        }
        let mut depth = HashMap::new();
        for n in &plan.nodes {
            let mut d = 0;
            let mut cur = n.id;
            while let Some(p) = parent.get(&cur) {
                d += 1;
                cur = *p;
                if d > plan.nodes.len() {
                    break;
                }
            }
            depth.insert(n.id, d);
        }
        let order = plan
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id, i))
            .collect();
        Self {
            parent,
            depth,
            order,
        }
    }

    fn ancestors(&self, id: i32) -> Vec<i32> {
        let mut out = vec![id];
        let mut cur = id;
        while let Some(p) = self.parent.get(&cur) {
            if out.contains(p) {
                break;
            }
            out.push(*p);
            cur = *p;
        }
        out
    }

    fn lca(&self, a: i32, b: i32) -> Option<i32> {
        let up = self.ancestors(a);
        self.ancestors(b).into_iter().find(|x| up.contains(x))
    }

    fn depth(&self, id: i32) -> usize {
        self.depth.get(&id).copied().unwrap_or(0)
    }
}

// ---- slots ------------------------------------------------------------------

struct Occurrence {
    slot: usize,
    ptr: *const (),
}

struct Slots {
    slots: Vec<SlotMapping>,
    occurrences: Vec<Occurrence>,
    /// Each occurrence is inside a quantifier.
    quantified: Vec<bool>,
}

fn collect_slots(pattern: &GraphPattern) -> Slots {
    let mut slots = Slots {
        slots: Vec::new(),
        occurrences: Vec::new(),
        quantified: Vec::new(),
    };
    fn visit(elements: &[PathElement], in_quantifier: bool, out: &mut Slots) {
        for e in elements {
            match e {
                PathElement::Vertex(v) => add(
                    out,
                    SlotKind::Vertex,
                    &v.filler,
                    v as *const _ as *const (),
                    in_quantifier,
                ),
                PathElement::Edge(ed) => add(
                    out,
                    SlotKind::Edge,
                    &ed.filler,
                    ed as *const _ as *const (),
                    in_quantifier || ed.quantifier.is_some(),
                ),
                PathElement::Group(g) => {
                    for alt in &g.alternatives {
                        visit(alt, in_quantifier || g.quantifier.is_some(), out);
                    }
                }
            }
        }
    }
    fn add(
        out: &mut Slots,
        kind: SlotKind,
        filler: &ElementFiller,
        ptr: *const (),
        quantified: bool,
    ) {
        let labels: Vec<String> = filler
            .label_expr()
            .map(|l| l.positive_names().into_iter().map(str::to_string).collect())
            .unwrap_or_default();
        let var = filler.variable.as_ref().map(|v| v.name.clone());
        let existing = var.as_ref().and_then(|name| {
            out.slots.iter().position(|s| {
                s.kind == kind && s.variable.as_deref().is_some_and(|v| name_eq(v, name))
            })
        });
        let slot = match existing {
            Some(i) => {
                for l in labels {
                    if !out.slots[i].labels.iter().any(|x| name_eq(x, &l)) {
                        out.slots[i].labels.push(l);
                    }
                }
                i
            }
            None => {
                out.slots.push(SlotMapping {
                    kind,
                    variable: var,
                    labels,
                    tables: Vec::new(),
                    reads: Vec::new(),
                    access: None,
                });
                out.slots.len() - 1
            }
        };
        out.occurrences.push(Occurrence { slot, ptr });
        out.quantified.push(quantified);
    }
    for p in &pattern.paths {
        visit(&p.elements, false, &mut slots);
    }
    slots
}

impl Slots {
    fn slot_of(&self, ptr: *const ()) -> Option<usize> {
        self.occurrences
            .iter()
            .find(|o| o.ptr == ptr)
            .map(|o| o.slot)
    }

    fn quantified_of(&self, ptr: *const ()) -> bool {
        self.occurrences
            .iter()
            .position(|o| o.ptr == ptr)
            .is_some_and(|i| self.quantified[i])
    }
}

fn push_unique(out: &mut Vec<String>, name: &str) {
    if !out.iter().any(|x| name_eq(x, name)) {
        out.push(name.to_string());
    }
}

/// Fill each slot's candidate tables.
fn resolve_tables(
    slots: &mut [SlotMapping],
    hops: &[(Option<usize>, usize, Option<usize>)],
    graph: Option<&PropertyGraph>,
) {
    let Some(g) = graph else {
        for s in slots.iter_mut() {
            s.tables = s.labels.clone();
        }
        return;
    };
    // Vertices first: edge narrowing needs them.
    for s in slots.iter_mut().filter(|s| s.kind == SlotKind::Vertex) {
        let mut tables = Vec::new();
        if s.labels.is_empty() {
            for v in &g.vertex_tables {
                push_unique(&mut tables, &v.table.name);
            }
        } else {
            for l in &s.labels {
                for v in g.vertex_tables_with_label(l) {
                    push_unique(&mut tables, &v.table.name);
                }
            }
            if tables.is_empty() {
                // A label the model does not know: take it as a table name.
                tables = s.labels.clone();
            }
        }
        s.tables = tables;
    }
    let vertex_aliases = |slot: Option<usize>, slots: &[SlotMapping]| -> Option<Vec<String>> {
        let s = &slots[slot?];
        if s.labels.is_empty() {
            return None; // any vertex
        }
        Some(
            g.vertex_tables
                .iter()
                .filter(|v| s.tables.iter().any(|t| name_eq(t, &v.table.name)))
                .map(|v| v.alias.clone())
                .collect(),
        )
    };
    for i in 0..slots.len() {
        if slots[i].kind != SlotKind::Edge {
            continue;
        }
        let mut tables = Vec::new();
        if slots[i].labels.is_empty() {
            for &(src, _, dst) in hops.iter().filter(|(_, e, _)| *e == i) {
                let (srcs, dsts) = (vertex_aliases(src, slots), vertex_aliases(dst, slots));
                let fits = |alias: &str, set: &Option<Vec<String>>| {
                    set.as_ref()
                        .is_none_or(|s| s.iter().any(|a| name_eq(a, alias)))
                };
                for e in &g.edge_tables {
                    let ok = e.is_unconstrained()
                        || e.connections.iter().any(|c| {
                            (fits(&c.source.vertex, &srcs) && fits(&c.destination.vertex, &dsts))
                                || (fits(&c.source.vertex, &dsts)
                                    && fits(&c.destination.vertex, &srcs))
                        });
                    if ok {
                        push_unique(&mut tables, &e.table.name);
                    }
                }
            }
        } else {
            for l in slots[i].labels.clone() {
                for e in g.edge_tables_with_label(&l) {
                    push_unique(&mut tables, &e.table.name);
                }
            }
            if tables.is_empty() {
                tables = slots[i].labels.clone();
            }
        }
        slots[i].tables = tables;
    }
}

// ---- assignment ---------------------------------------------------------------

/// Max slots sharing one table for which every assignment is tried.
const MAX_PERMUTED: usize = 6;

/// Rounds of re-choosing each shared table's assignment with the others
/// fixed; two settle every pattern a statement realistically has.
const ROUNDS: usize = 3;

/// Every injective map of `k` reads onto `n` slots, as slot positions per
/// read (`n!/(n-k)!` of them; callers keep `n` at most [`MAX_PERMUTED`]).
fn injections(k: usize, n: usize) -> Vec<Vec<usize>> {
    fn go(k: usize, prefix: &mut Vec<usize>, used: &mut Vec<bool>, out: &mut Vec<Vec<usize>>) {
        if prefix.len() == k {
            out.push(prefix.clone());
            return;
        }
        for i in 0..used.len() {
            if !used[i] {
                used[i] = true;
                prefix.push(i);
                go(k, prefix, used, out);
                prefix.pop();
                used[i] = false;
            }
        }
    }
    let mut out = Vec::new();
    if k <= n {
        go(k, &mut Vec::new(), &mut vec![false; n], &mut out);
    }
    out
}

/// Edge columns of each hop's edge table, `(source, destination)`, from the
/// graph model; empty when unknown (no model, engine-managed references).
type HopColumns = Vec<(Vec<String>, Vec<String>)>;

/// The read that stands for vertex slot `v` at hop `h`: its own read, or,
/// when the engine never reads the vertex table (a join it could skip),
/// the edge read of an earlier hop on the same vertex: the vertex is where
/// the two edges meet, and the later hop is the one that joins there.
fn endpoint_read(
    reads: &[Vec<i32>],
    hops: &[(Option<usize>, usize, Option<usize>)],
    h: usize,
    v: usize,
) -> Option<i32> {
    reads[v].first().copied().or_else(|| {
        hops.iter()
            .enumerate()
            .take(h)
            .filter(|(_, (s, _, d))| *s == Some(v) || *d == Some(v))
            .find_map(|(_, (_, e, _))| reads[*e].first().copied())
    })
}

/// Score an assignment. Primary: the join condition between a hop's edge
/// read and an endpoint names the edge column for that endpoint's side
/// (`transfer.src_account = account.account_id` puts that account at the
/// source). Secondary: how deep the edge read meets each endpoint read;
/// deeper means joined sooner, which is how a pattern's hops are planned.
fn hop_score(
    plan: &ExecutionPlan,
    tree: &Tree,
    reads: &[Vec<i32>],
    hops: &[(Option<usize>, usize, Option<usize>)],
    columns: &HopColumns,
) -> usize {
    let node = |id: i32| plan.nodes.iter().find(|n| n.id == id);
    let conditions = |n: &PlanNode, text: &mut String| {
        for part in [&n.join_predicate, &n.index_cond, &n.filter]
            .into_iter()
            .flatten()
        {
            text.push(' ');
            text.push_str(part);
        }
    };
    let mut depth = 0;
    let mut predicates = 0;
    for (h, &(s, e, d)) in hops.iter().enumerate() {
        let Some(er) = reads[e].first().copied() else {
            continue;
        };
        let (src_cols, dst_cols) = columns.get(h).cloned().unwrap_or_default();
        for (v, own, other) in [(s, &src_cols, &dst_cols), (d, &dst_cols, &src_cols)] {
            let Some(v) = v else { continue };
            let Some(vr) = endpoint_read(reads, hops, h, v) else {
                continue;
            };
            let Some(l) = tree.lca(er, vr) else { continue };
            depth += tree.depth(l);
            let mut text = String::new();
            if let Some(j) = join_at_or_above(plan, tree, l).and_then(node) {
                conditions(j, &mut text);
            }
            for id in [er, vr] {
                if let Some(n) = node(id) {
                    conditions(n, &mut text);
                }
            }
            let names = |cols: &Vec<String>| cols.iter().any(|c| mentions(&text, c));
            if names(own) && !names(other) {
                predicates += 1;
            }
        }
    }
    predicates * 1000 + depth
}

/// `text` names column `col` as a whole word (so `person_id` does not match
/// inside `other_person_id`).
fn mentions(text: &str, col: &str) -> bool {
    if col.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    find_word(&lower, &col.to_ascii_lowercase(), 0).is_some()
}

struct Assignment {
    reads: Vec<Vec<i32>>,
    unmatched: Vec<i32>,
    ambiguous_slots: Vec<usize>,
}

/// Reads of one table that several slots could own.
struct SharedGroup {
    ids: Vec<i32>,
    targets: Vec<usize>,
    /// Slot position per read.
    current: Vec<usize>,
    tied: bool,
}

fn assign(
    plan: &ExecutionPlan,
    tree: &Tree,
    slots: &[SlotMapping],
    hops: &[(Option<usize>, usize, Option<usize>)],
    columns: &HopColumns,
) -> Assignment {
    let mut reads: Vec<Vec<i32>> = vec![Vec::new(); slots.len()];
    let mut unmatched = Vec::new();
    let mut ambiguous_slots = Vec::new();
    // (table, candidate slots, read ids) for reads matched by table only.
    let mut by_table: Vec<(String, Vec<usize>, Vec<i32>)> = Vec::new();

    for node in &plan.nodes {
        let Some(rel) = node.relation.as_deref() else {
            continue;
        };
        if category(plan, node).is_join() {
            continue;
        }
        let table = bare(rel);
        // Alias first: SQL Server prints the MATCH aliases.
        if let Some(alias) = node.alias.as_deref().map(bare)
            && let Some(i) = slots.iter().position(|s| {
                s.variable.as_deref().is_some_and(|v| name_eq(v, alias))
                    && (s.tables.is_empty() || s.tables.iter().any(|t| name_eq(t, table)))
            })
        {
            reads[i].push(node.id);
            continue;
        }
        let candidates: Vec<usize> = slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.tables.iter().any(|t| name_eq(t, table)))
            .map(|(i, _)| i)
            .collect();
        if candidates.is_empty() {
            unmatched.push(node.id);
            continue;
        }
        match by_table
            .iter_mut()
            .find(|(t, c, _)| name_eq(t, table) && *c == candidates)
        {
            Some((_, _, ids)) => ids.push(node.id),
            None => by_table.push((table.to_string(), candidates, vec![node.id])),
        }
    }

    let mut groups: Vec<SharedGroup> = Vec::new();
    for (_, cands, ids) in by_table {
        // Slots already served by an alias match keep that.
        let open: Vec<usize> = cands
            .iter()
            .copied()
            .filter(|c| reads[*c].is_empty())
            .collect();
        let targets = if open.is_empty() { cands } else { open };
        if targets.len() == 1 {
            reads[targets[0]].extend(&ids);
        } else if ids.len() <= targets.len() && targets.len() <= MAX_PERMUTED {
            let current: Vec<usize> = (0..ids.len()).collect();
            for (k, pos) in current.iter().enumerate() {
                reads[targets[*pos]].push(ids[k]);
            }
            groups.push(SharedGroup {
                ids,
                targets,
                current,
                tied: false,
            });
        } else {
            // More reads than slots (recursive parts read a table again) or
            // too many to try: plan order, wrapping, and say it is a guess.
            let mut sorted = ids;
            sorted.sort_by_key(|id| tree.order.get(id).copied().unwrap_or(usize::MAX));
            for (k, id) in sorted.iter().enumerate() {
                reads[targets[k % targets.len()]].push(*id);
            }
            ambiguous_slots.extend(targets.iter().copied());
        }
    }

    // Coordinate descent: re-choose each group with the others fixed.
    for _ in 0..ROUNDS {
        let mut changed = false;
        for g in &mut groups {
            for t in &g.targets {
                reads[*t].retain(|r| !g.ids.contains(r));
            }
            let mut best: Option<(usize, Vec<usize>)> = None;
            let mut tied = false;
            for inj in injections(g.ids.len(), g.targets.len()) {
                let mut trial = reads.clone();
                for (k, pos) in inj.iter().enumerate() {
                    trial[g.targets[*pos]].push(g.ids[k]);
                }
                let score = hop_score(plan, tree, &trial, hops, columns);
                match &best {
                    Some((b, _)) if score < *b => {}
                    Some((b, _)) if score == *b => tied = true,
                    _ => {
                        tied = false;
                        best = Some((score, inj));
                    }
                }
            }
            if let Some((_, inj)) = best {
                if inj != g.current {
                    changed = true;
                }
                g.current = inj;
                g.tied = tied;
            }
            for (k, pos) in g.current.iter().enumerate() {
                reads[g.targets[*pos]].push(g.ids[k]);
            }
        }
        if !changed {
            break;
        }
    }
    for g in &groups {
        if g.tied {
            ambiguous_slots.extend(g.targets.iter().copied());
        }
    }
    for r in &mut reads {
        r.sort_by_key(|id| tree.order.get(id).copied().unwrap_or(usize::MAX));
        r.dedup();
    }
    Assignment {
        reads,
        unmatched,
        ambiguous_slots,
    }
}

// ---- hops -----------------------------------------------------------------------

/// Nearest join at or above `id`.
fn join_at_or_above(plan: &ExecutionPlan, tree: &Tree, id: i32) -> Option<i32> {
    tree.ancestors(id).into_iter().find(|a| {
        plan.nodes
            .iter()
            .find(|n| n.id == *a)
            .is_some_and(|n| category(plan, n).is_join())
    })
}

fn filler_text(f: &ElementFiller) -> String {
    let mut s = f
        .variable
        .as_ref()
        .map(|v| v.name.clone())
        .unwrap_or_default();
    if let Some(l) = f.label_expr() {
        let names = l.positive_names();
        if !names.is_empty() {
            s.push(':');
            s.push_str(&names.join("|"));
        }
    }
    s
}

fn hop_text(src: Option<&VertexPattern>, e: &EdgePattern, dst: Option<&VertexPattern>) -> String {
    let v = |p: Option<&VertexPattern>| {
        format!(
            "({})",
            p.map(|p| filler_text(&p.filler)).unwrap_or_default()
        )
    };
    let inner = filler_text(&e.filler);
    let body = if inner.is_empty() {
        String::new()
    } else {
        format!("[{inner}]")
    };
    let q = match e.quantifier {
        Some(q) => match q.max {
            Some(m) if m == q.min => format!("{{{m}}}"),
            Some(m) => format!("{{{},{m}}}", q.min),
            None => format!("{{{},}}", q.min),
        },
        None => String::new(),
    };
    let arrow = match e.direction {
        EdgeDirection::Right => format!("-{body}->{q}"),
        EdgeDirection::Left => format!("<-{body}-{q}"),
        EdgeDirection::Any => format!("-{body}-{q}"),
        EdgeDirection::Undirected => format!("~{body}~{q}"),
    };
    format!("{}{arrow}{}", v(src), v(dst))
}

/// Map `plan` onto `pattern`. `graph` supplies label-to-table mapping when
/// known; without it labels are read as table names.
pub fn annotate_plan(
    plan: &ExecutionPlan,
    pattern: &GraphPattern,
    graph: Option<&PropertyGraph>,
) -> PlanGraphAnnotations {
    let tree = Tree::new(plan);
    let collected = collect_slots(pattern);
    let raw_hops = pattern.hops();
    // (source slot, edge slot, destination slot) in edge direction order.
    let hop_slots: Vec<(Option<usize>, usize, Option<usize>)> = raw_hops
        .iter()
        .filter_map(|h| {
            let (s, d) = h.oriented();
            Some((
                s.and_then(|v| collected.slot_of(v as *const _ as *const ())),
                collected.slot_of(h.edge as *const _ as *const ())?,
                d.and_then(|v| collected.slot_of(v as *const _ as *const ())),
            ))
        })
        .collect();
    let mut slots = collected.slots.clone();
    resolve_tables(&mut slots, &hop_slots, graph);
    let columns: HopColumns = hop_slots
        .iter()
        .map(|&(_, e, _)| {
            graph
                .and_then(|g| {
                    let t = slots[e].tables.first()?;
                    let et = g.edge_tables.iter().find(|x| name_eq(&x.table.name, t))?;
                    let c = et.connections.first()?;
                    Some((
                        c.source.edge_columns.clone(),
                        c.destination.edge_columns.clone(),
                    ))
                })
                .unwrap_or_default()
        })
        .collect();
    let assignment = assign(plan, &tree, &slots, &hop_slots, &columns);
    let node = |id: i32| plan.nodes.iter().find(|n| n.id == id);
    for (i, s) in slots.iter_mut().enumerate() {
        s.reads = assignment.reads[i].clone();
        s.access = s
            .reads
            .first()
            .and_then(|id| node(*id))
            .map(|n| access_kind(plan, n));
    }

    let mut hops = Vec::new();
    for (index, (h, &(src, edge_slot, dst))) in raw_hops.iter().zip(&hop_slots).enumerate() {
        let edge_reads = slots[edge_slot].reads.clone();
        let mut joins: Vec<i32> = Vec::new();
        if let Some(er) = edge_reads.first() {
            for v in [src, dst].into_iter().flatten() {
                if let Some(vr) = endpoint_read(&assignment.reads, &hop_slots, index, v)
                    && let Some(l) = tree.lca(*er, vr)
                    && let Some(j) = join_at_or_above(plan, &tree, l)
                    && !joins.contains(&j)
                {
                    joins.push(j);
                }
            }
        }
        joins.sort_by_key(|j| std::cmp::Reverse(tree.depth(*j)));
        let completing_node = joins.last().copied().or(edge_reads.first().copied());
        let completing = completing_node.and_then(node);
        let estimated_rows = completing.map(|n| n.estimated_rows);
        let actual_rows = completing.and_then(|n| n.actual_rows_per_loop());
        let edge_access = edge_reads
            .first()
            .and_then(|id| node(*id))
            .map(|n| access_kind(plan, n));
        let mut flags = Vec::new();
        if edge_reads.is_empty() {
            flags.push(HopFlag::EdgeNotFound);
        }
        if edge_access == Some(AccessKind::FullScan) {
            flags.push(HopFlag::EdgeFullScan);
        }
        let mut ann = HopAnnotation {
            number: hops.len() + 1,
            text: hop_text(h.source, h.edge, h.destination),
            source_slot: src,
            edge_slot,
            destination_slot: dst,
            edge_label: slots[edge_slot].labels.first().cloned(),
            quantified: collected.quantified_of(h.edge as *const _ as *const ()),
            edge_reads,
            joins,
            completing_node,
            operator: completing.map(|n| {
                if n.physical_op.is_empty() {
                    n.logical_op.clone()
                } else {
                    n.physical_op.clone()
                }
            }),
            estimated_rows,
            actual_rows,
            edge_access,
            flags,
        };
        if let Some(f) = ann.estimate_factor()
            && !(0.1..10.0).contains(&f)
        {
            ann.flags.push(HopFlag::Misestimate { factor: f });
        }
        if [src, Some(edge_slot), dst]
            .into_iter()
            .flatten()
            .any(|s| assignment.ambiguous_slots.contains(&s))
        {
            ann.flags.push(HopFlag::Ambiguous);
        }
        hops.push(ann);
    }
    PlanGraphAnnotations {
        source: PatternSource::Given,
        slots,
        hops,
        unmatched_reads: assignment.unmatched,
    }
}

/// `(alias, table)` pairs for SQL Server `MATCH` labels: from the plan's
/// reads (alias + relation) and, as a fallback, the statement's FROM list.
fn sqlserver_aliases(plan: &ExecutionPlan, sql: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for n in &plan.nodes {
        if let (Some(rel), Some(alias)) = (&n.relation, &n.alias)
            && !out.iter().any(|(a, _)| name_eq(a, bare(alias)))
        {
            out.push((bare(alias).to_string(), bare(rel).to_string()));
        }
    }
    for (alias, table) in from_list_aliases(sql) {
        if !out.iter().any(|(a, _)| name_eq(a, &alias)) {
            out.push((alias, table));
        }
    }
    out
}

/// `FROM a AS x, b y, c` → `[(x, a), (y, b), (c, c)]`, from the first FROM
/// up to WHERE (comma joins only, which is what MATCH requires).
fn from_list_aliases(sql: &str) -> Vec<(String, String)> {
    let lower = sql.to_ascii_lowercase();
    let Some(from) = find_word(&lower, "from", 0) else {
        return Vec::new();
    };
    let start = from + 4;
    let end = find_word(&lower, "where", start).unwrap_or(sql.len());
    sql[start..end]
        .split(',')
        .filter_map(|item| {
            let words: Vec<&str> = item.split_whitespace().collect();
            let table = bare(words.first()?).to_string();
            let alias = match words.as_slice() {
                [_, kw, a, ..] if kw.eq_ignore_ascii_case("as") => bare(a).to_string(),
                [_, a, ..] => bare(a).to_string(),
                _ => table.clone(),
            };
            Some((alias, table))
        })
        .collect()
}

fn find_word(lower: &str, word: &str, from: usize) -> Option<usize> {
    let b = lower.as_bytes();
    let is_word = |c: u8| c.is_ascii_alphanumeric() || c == b'_';
    let mut i = from;
    while let Some(off) = lower.get(i..)?.find(word) {
        let at = i + off;
        let before_ok = at == 0 || !is_word(b[at - 1]);
        let after_ok = b.get(at + word.len()).is_none_or(|c| !is_word(*c));
        if before_ok && after_ok {
            return Some(at);
        }
        i = at + word.len();
    }
    None
}

/// Find the graph pattern in `sql` and map `plan` onto it. Tries SQL/PGQ
/// `GRAPH_TABLE` calls, then AGE `cypher()` calls, then SQL Server
/// `MATCH`. Several calls of one kind are annotated as one pattern. `None`
/// when the statement has no graph pattern.
pub fn annotate_statement(
    plan: &ExecutionPlan,
    sql: &str,
    graph: Option<&PropertyGraph>,
) -> Option<PlanGraphAnnotations> {
    let (source, pattern) = locate_pattern(plan, sql)?;
    if pattern.paths.is_empty() {
        return None;
    }
    let mut ann = annotate_plan(plan, &pattern, graph);
    ann.source = source;
    Some(ann)
}

fn merge(patterns: impl Iterator<Item = GraphPattern>) -> GraphPattern {
    let mut out = GraphPattern::default();
    for p in patterns {
        out.paths.extend(p.paths);
    }
    out
}

fn locate_pattern(plan: &ExecutionPlan, sql: &str) -> Option<(PatternSource, GraphPattern)> {
    let tables = find_graph_table_calls(sql);
    if !tables.is_empty() {
        return Some((
            PatternSource::GraphTable,
            merge(tables.into_iter().map(|c| c.pattern.pattern)),
        ));
    }
    let age = find_age_cypher_calls(sql);
    if !age.is_empty() {
        return Some((
            PatternSource::AgeCypher,
            merge(age.iter().filter_map(|c| {
                parse_first_cypher_match(c.query_span.slice(sql)).map(|(_, p)| p.pattern)
            })),
        ));
    }
    let calls = find_sqlserver_match_calls(sql);
    if calls.is_empty() {
        return None;
    }
    let owned = sqlserver_aliases(plan, sql);
    let aliases: Vec<(&str, &str)> = owned
        .iter()
        .map(|(a, t)| (a.as_str(), t.as_str()))
        .collect();
    Some((
        PatternSource::SqlServerMatch,
        merge(
            calls
                .iter()
                .map(|c| parse_sqlserver_call(sql, c, &aliases).pattern),
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plans::dialects::PlanDialect;
    use crate::plans::model::PlanEdge;
    use sqlly_lang::graph::model::sample_social_graph;
    use sqlly_lang::graph::pattern::{parse_cypher_pattern, parse_pgq_pattern};

    fn node(id: i32, op: &str, rel: Option<&str>, alias: Option<&str>) -> PlanNode {
        PlanNode {
            id,
            logical_op: op.into(),
            physical_op: op.into(),
            relation: rel.map(str::to_string),
            alias: alias.map(str::to_string),
            ..Default::default()
        }
    }

    fn rows(mut n: PlanNode, est: f64, actual: Option<f64>) -> PlanNode {
        n.estimated_rows = est;
        n.actual_rows = actual;
        n
    }

    fn join(mut n: PlanNode, predicate: &str) -> PlanNode {
        n.join_predicate = Some(predicate.into());
        n
    }

    fn plan(dialect: PlanDialect, nodes: Vec<PlanNode>, edges: &[(i32, i32)]) -> ExecutionPlan {
        ExecutionPlan {
            nodes,
            edges: edges
                .iter()
                .map(|&(from_node, to_node)| PlanEdge { from_node, to_node })
                .collect(),
            dialect: Some(dialect),
            ..Default::default()
        }
    }

    /// PostgreSQL shape of `(a IS Person)-[k IS Knows]->(b IS Person)`:
    ///
    /// ```text
    /// 1 Hash Join (k.other_person_id = b.id)     est 50, actual 900
    ///   2 Hash Join (k.person_id = a.id)         est 40, actual 45
    ///     3 Seq Scan on knows k
    ///     4 Hash
    ///       5 Index Scan on person a (a.id = 1)
    ///   6 Hash
    ///     7 Seq Scan on person b
    /// ```
    fn pg_knows() -> ExecutionPlan {
        let mut a = node(5, "Index Scan", Some("person"), Some("a"));
        a.index_cond = Some("(id = 1)".into());
        plan(
            PlanDialect::Postgres,
            vec![
                join(
                    rows(node(1, "Hash Join", None, None), 50.0, Some(900.0)),
                    "(k.other_person_id = b.id)",
                ),
                join(
                    rows(node(2, "Hash Join", None, None), 40.0, Some(45.0)),
                    "(k.person_id = a.id)",
                ),
                node(3, "Seq Scan", Some("knows"), Some("k")),
                node(4, "Hash", None, None),
                a,
                node(6, "Hash", None, None),
                node(7, "Seq Scan", Some("person"), Some("b")),
            ],
            &[(1, 2), (2, 3), (2, 4), (4, 5), (1, 6), (6, 7)],
        )
    }

    #[test]
    fn pgq_hop_maps_to_both_joins_with_rows_and_flags() {
        let p = parse_pgq_pattern("(a IS Person)-[k IS Knows]->(b IS Person)").pattern;
        let g = sample_social_graph();
        let ann = annotate_plan(&pg_knows(), &p, Some(&g));
        assert!(ann.has_mapping());
        assert_eq!(ann.slots.len(), 3);
        assert_eq!(ann.slots[0].reads, vec![5]);
        assert_eq!(ann.slots[0].access, Some(AccessKind::IndexSeek));
        assert_eq!(ann.slots[1].reads, vec![3]);
        assert_eq!(ann.slots[2].reads, vec![7]);
        let h = &ann.hops[0];
        assert_eq!(h.number, 1);
        assert_eq!(h.text, "(a:Person)-[k:Knows]->(b:Person)");
        assert_eq!(h.edge_label.as_deref(), Some("Knows"));
        assert_eq!(h.joins, vec![2, 1], "lowest join first");
        assert_eq!(h.completing_node, Some(1));
        assert_eq!(h.operator.as_deref(), Some("Hash Join"));
        assert_eq!(h.estimated_rows, Some(50.0));
        assert_eq!(h.actual_rows, Some(900.0));
        assert_eq!(h.edge_access, Some(AccessKind::FullScan));
        assert!(h.flags.contains(&HopFlag::EdgeFullScan));
        assert!(
            matches!(h.flags.iter().find(|f| f.key() == "misestimate"), Some(HopFlag::Misestimate { factor }) if *factor == 18.0)
        );
        assert!(ann.unmatched_reads.is_empty());
        assert_eq!(ann.hop_for_node(2).map(|h| h.number), Some(1));
        assert_eq!(ann.hop_for_node(7), None, "vertex reads are not hop nodes");
        let roles = ann.node_roles();
        assert_eq!(roles[0], (1, NodeRole::CompletesHop { hop: 1 }));
        assert!(roles.contains(&(3, NodeRole::EdgeRead { hop: 1 })));
        assert!(roles.contains(&(7, NodeRole::VertexRead { slot: 2 })));
        let ev = ann.index_evidence(&pg_knows());
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].table.name, "knows");
        assert!(ev[0].full_scan);
        assert_eq!(ev[0].hop, Some(1));
    }

    #[test]
    fn shared_table_assignment_does_not_depend_on_aliases() {
        // Same plan without aliases: person is read twice, and both reads
        // sit one join away from the edge read. The join conditions decide:
        // `k.person_id = a.id` puts the source vertex under join 2, even
        // with the pattern written right to left.
        let mut p = pg_knows();
        for n in &mut p.nodes {
            n.alias = None;
        }
        let pat = parse_pgq_pattern("(b IS Person)<-[k IS Knows]-(a IS Person)").pattern;
        let ann = annotate_plan(&p, &pat, Some(&sample_social_graph()));
        let h = &ann.hops[0];
        // Oriented: source is `a` (slot 2), destination `b` (slot 0).
        assert_eq!(h.source_slot, Some(2));
        assert_eq!(h.destination_slot, Some(0));
        assert_eq!(h.text, "(b:Person)<-[k:Knows]-(a:Person)");
        assert_eq!(
            ann.slots[2].reads,
            vec![5],
            "a is the source, read under join 2"
        );
        assert_eq!(ann.slots[0].reads, vec![7]);
        assert_eq!(h.joins.len(), 2);
        assert_eq!(h.completing_node, Some(1));
        assert!(!h.flags.contains(&HopFlag::Ambiguous));
    }

    #[test]
    fn two_hops_without_a_graph_model_use_labels_as_tables() {
        // SQL Server: Person p1 -Knows-> Person p2 -WorksAt-> Company c,
        // nested loops, aliases printed.
        let p = plan(
            PlanDialect::SqlServer,
            vec![
                node(0, "Nested Loops", None, None),
                node(1, "Nested Loops", None, None),
                node(2, "Hash Match", None, None),
                node(3, "Clustered Index Scan", Some("Person"), Some("p1")),
                node(4, "Clustered Index Scan", Some("Knows"), Some("k")),
                node(5, "Clustered Index Seek", Some("Person"), Some("p2")),
                node(6, "Index Seek", Some("WorksAt"), Some("w")),
                node(7, "Clustered Index Seek", Some("Company"), Some("c")),
            ],
            &[(0, 1), (0, 7), (1, 2), (1, 6), (2, 3), (2, 4), (1, 5)],
        );
        let sql = "SELECT p2.name FROM Person p1, Knows k, Person p2, WorksAt w, Company c WHERE MATCH(p1-(k)->p2-(w)->c)";
        let ann = annotate_statement(&p, sql, None).unwrap();
        assert_eq!(ann.source, PatternSource::SqlServerMatch);
        assert_eq!(ann.hops.len(), 2);
        let h1 = &ann.hops[0];
        assert_eq!(h1.text, "(p1:Person)-[k:Knows]->(p2:Person)");
        assert_eq!(h1.edge_reads, vec![4]);
        assert_eq!(h1.joins, vec![2, 1]);
        let h2 = &ann.hops[1];
        assert_eq!(h2.edge_reads, vec![6]);
        assert_eq!(h2.edge_access, Some(AccessKind::IndexSeek));
        assert_eq!(h2.completing_node, Some(0));
        assert!(!h2.flags.contains(&HopFlag::EdgeFullScan));
    }

    #[test]
    fn graph_table_statement_is_found_and_labels_resolve_through_the_model() {
        let sql = "SELECT * FROM GRAPH_TABLE (social MATCH (a IS Person)-[e]->(c IS Company) COLUMNS (a.name, c.name))";
        let p = plan(
            PlanDialect::Postgres,
            vec![
                node(1, "Hash Join", None, None),
                node(2, "Nested Loop", None, None),
                node(3, "Seq Scan", Some("person"), None),
                node(4, "Index Scan", Some("works_at"), None),
                node(5, "Hash", None, None),
                node(6, "Seq Scan", Some("company"), None),
                node(7, "Seq Scan", Some("audit_log"), None),
            ],
            &[(1, 2), (2, 3), (2, 4), (1, 5), (5, 6), (1, 7)],
        );
        let ann = annotate_statement(&p, sql, Some(&sample_social_graph())).unwrap();
        assert_eq!(ann.source, PatternSource::GraphTable);
        // The unlabelled edge narrows to works_at (Person -> Company).
        assert_eq!(ann.slots[1].tables, vec!["works_at"]);
        assert_eq!(ann.hops[0].edge_reads, vec![4]);
        assert_eq!(ann.unmatched_reads, vec![7]);
    }

    #[test]
    fn age_cypher_call_and_quantified_hops() {
        let sql = "SELECT * FROM cypher('social', $$ MATCH (a:Person)-[:KNOWS*1..3]->(b:Person) RETURN b $$) AS (b agtype)";
        let p = plan(
            PlanDialect::Postgres,
            vec![
                node(1, "Hash Join", None, None),
                node(2, "Seq Scan", Some("Person"), None),
                node(3, "Recursive Union", None, None),
                node(4, "Seq Scan", Some("KNOWS"), None),
                node(5, "Seq Scan", Some("KNOWS"), None),
            ],
            &[(1, 2), (1, 3), (3, 4), (3, 5)],
        );
        let ann = annotate_statement(&p, sql, None).unwrap();
        assert_eq!(ann.source, PatternSource::AgeCypher);
        let h = &ann.hops[0];
        assert!(h.quantified);
        assert_eq!(
            h.edge_reads,
            vec![4, 5],
            "both recursive reads belong to the hop"
        );
        assert_eq!(h.text, "(a:Person)-[:KNOWS]->{1,3}(b:Person)");
    }

    #[test]
    fn statements_without_graph_text_are_skipped() {
        let p = pg_knows();
        assert!(annotate_statement(&p, "SELECT * FROM person WHERE id = 1", None).is_none());
        assert!(annotate_statement(&p, "", None).is_none());
    }

    #[test]
    fn missing_reads_are_flagged_not_fatal() {
        let pat = parse_cypher_pattern("(a:Person)-[r:Follows]->(b)").pattern;
        let ann = annotate_plan(&pg_knows(), &pat, None);
        assert!(!ann.has_mapping());
        assert!(ann.hops[0].flags.contains(&HopFlag::EdgeNotFound));
        assert_eq!(ann.hops[0].completing_node, None);
        // Malformed plans (cycles, self edges) do not hang.
        let mut cyc = pg_knows();
        cyc.edges.push(PlanEdge {
            from_node: 3,
            to_node: 1,
        });
        cyc.edges.push(PlanEdge {
            from_node: 2,
            to_node: 2,
        });
        let _ = annotate_plan(&cyc, &pat, None);
    }

    fn fraud_graph() -> PropertyGraph {
        use sqlly_lang::graph::{EdgeConnection, EdgeEndpoint, EdgeTable, LabelDef, VertexTable};
        let vertex = |name: &str, key: &str| VertexTable {
            alias: name.into(),
            table: TableRef::new(Some("fraud"), name),
            key: vec![key.into()],
            labels: vec![LabelDef::new(name, &[])],
        };
        let edge = |table: &str, label: &str, src: (&str, &str), dst: (&str, &str)| EdgeTable {
            alias: table.into(),
            table: TableRef::new(Some("fraud"), table),
            key: vec![],
            connections: vec![EdgeConnection {
                source: EdgeEndpoint {
                    vertex: src.0.into(),
                    edge_columns: vec![src.1.into()],
                    vertex_columns: vec![],
                },
                destination: EdgeEndpoint {
                    vertex: dst.0.into(),
                    edge_columns: vec![dst.1.into()],
                    vertex_columns: vec![],
                },
            }],
            labels: vec![LabelDef::new(label, &[])],
        };
        PropertyGraph {
            schema: Some("fraud".into()),
            name: "money".into(),
            dialect: None,
            vertex_tables: vec![
                vertex("account", "account_id"),
                vertex("device", "device_id"),
            ],
            edge_tables: vec![
                edge(
                    "transfer",
                    "sent",
                    ("account", "src_account"),
                    ("account", "dst_account"),
                ),
                edge(
                    "login",
                    "used",
                    ("account", "account_id"),
                    ("device", "device_id"),
                ),
            ],
        }
    }

    fn cond(mut n: PlanNode, index_cond: &str) -> PlanNode {
        n.index_cond = Some(index_cond.into());
        n
    }

    /// The demo D5 shape (docs/graph/demos/d5-why-is-hop-3-slow.md): the
    /// device vertex is never read, the two `used` hops meet in a hash join
    /// on `device_id`, and hop 3 walks `login` backwards with a parallel
    /// sequential scan. Plan aliases (`login`, `login_1`, `account_1`) say
    /// nothing about which pattern element is which.
    #[test]
    fn three_hop_fraud_plan_finds_the_backwards_hop() {
        let sql = "SELECT DISTINCT suspect, shared_device FROM GRAPH_TABLE (fraud.money \
            MATCH (a IS account WHERE a.account_id = 1001)-[IS sent]->(b IS account) \
                  -[IS used]->(d IS device)<-[IS used]-(c IS account) \
            WHERE c.account_id <> b.account_id \
            COLUMNS (c.account_id AS suspect, d.device_id AS shared_device)) ORDER BY suspect";
        let p = plan(
            PlanDialect::Postgres,
            vec![
                node(0, "Nested Loop", None, None),
                join(
                    rows(node(1, "Hash Join", None, None), 40.0, Some(89.0)),
                    "(login_1.device_id = login.device_id)",
                ),
                node(2, "Nested Loop", None, None),
                node(3, "Nested Loop", None, None),
                cond(
                    node(4, "Index Only Scan", Some("account"), Some("account")),
                    "(account_id = 1001)",
                ),
                cond(
                    node(5, "Index Scan", Some("transfer"), None),
                    "(src_account = account.account_id)",
                ),
                cond(
                    node(6, "Index Only Scan", Some("login"), Some("login")),
                    "(account_id = transfer.dst_account)",
                ),
                node(7, "Hash", None, None),
                node(8, "Gather", None, None),
                node(9, "Parallel Seq Scan", Some("login"), Some("login_1")),
                cond(
                    node(10, "Index Only Scan", Some("account"), Some("account_1")),
                    "(account_id = login_1.account_id)",
                ),
            ],
            &[
                (0, 1),
                (0, 10),
                (1, 2),
                (1, 7),
                (2, 3),
                (2, 6),
                (3, 4),
                (3, 5),
                (7, 8),
                (8, 9),
            ],
        );
        let ann = annotate_statement(&p, sql, Some(&fraud_graph())).unwrap();
        let var = |name: &str| {
            ann.slots
                .iter()
                .find(|s| s.variable.as_deref() == Some(name))
                .unwrap()
        };
        assert_eq!(var("a").reads, vec![4]);
        assert_eq!(var("b").reads, Vec::<i32>::new());
        assert_eq!(var("c").reads, vec![10]);
        assert_eq!(var("d").reads, Vec::<i32>::new());
        let hops: Vec<(Vec<i32>, Option<i32>)> = ann
            .hops
            .iter()
            .map(|h| (h.edge_reads.clone(), h.completing_node))
            .collect();
        assert_eq!(
            hops,
            vec![(vec![5], Some(3)), (vec![6], Some(2)), (vec![9], Some(0))]
        );
        let hop3 = &ann.hops[2];
        assert_eq!(hop3.text, "(d:device)<-[:used]-(c:account)");
        assert_eq!(hop3.joins, vec![1, 0], "the device hash join, then c");
        assert_eq!(hop3.edge_access, Some(AccessKind::FullScan));
        assert!(hop3.flags.contains(&HopFlag::EdgeFullScan));
        assert!(!hop3.flags.contains(&HopFlag::Ambiguous));
        assert!(!ann.hops[1].flags.contains(&HopFlag::EdgeFullScan));
        let evidence = ann.index_evidence(&p);
        let full: Vec<(&str, Option<usize>)> = evidence
            .iter()
            .filter(|e| e.full_scan)
            .map(|e| (e.table.name.as_str(), e.hop))
            .collect();
        assert_eq!(full, vec![("login", Some(3))]);
    }

    #[test]
    fn from_list_aliases_reads_comma_joins() {
        assert_eq!(
            from_list_aliases(
                "select 1 from dbo.Person AS p1, [Knows] k, Person where match(p1-(k)->Person)"
            ),
            vec![
                ("p1".to_string(), "Person".to_string()),
                ("k".to_string(), "Knows".to_string()),
                ("Person".to_string(), "Person".to_string())
            ]
        );
        assert!(from_list_aliases("select 1").is_empty());
        assert_eq!(bare("[dbo].[Person]"), "Person");
        assert_eq!(bare("\"social\".\"KNOWS\""), "KNOWS");
    }
}
