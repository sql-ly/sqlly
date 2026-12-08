//! The scene: what is on the canvas (spec §8, §14).
//!
//! - Every node and edge records which expansions introduced it
//!   (provenance). Collapsing an expansion removes only elements no other
//!   expansion, root, pin or selection still needs (G06, G08).
//! - Hiding (scene filter) never queries and never removes; removing takes
//!   elements off the canvas only; database filters live in the IR.
//! - Every request gets a [`RequestTicket`]. Results for a superseded,
//!   cancelled or other-database ticket are rejected as stale (G10, G11).
//! - Node/edge caps are enforced on apply; what did not fit is counted and
//!   the expansion is marked truncated, so a full-looking diagram never
//!   implies complete data (§8).
//! - Undo/redo covers scene actions only, never database writes (§4).
//!
//! Render state (positions, velocities) lives here only as the pinned or
//! last-settled position; the layout engine owns the simulation.

use super::identity::{EdgeIdentity, NodeIdentity, SourceScope};
use super::ir::{DEFAULT_SCENE_EDGE_CAP, DEFAULT_SCENE_NODE_CAP};
use super::schema::TypeId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap};

pub type ExpansionId = u64;

/// A node arriving from a query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaNode {
    pub id: NodeIdentity,
    pub type_id: TypeId,
    pub caption: String,
    /// Light properties only; wide values are fetched on inspection.
    pub properties: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaEdge {
    pub id: EdgeIdentity,
    pub type_id: TypeId,
    pub properties: Map<String, Value>,
}

/// An ordered path from a path query.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaPath {
    pub nodes: Vec<NodeIdentity>,
    pub edges: Vec<EdgeIdentity>,
}

/// What one query result adds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphDelta {
    pub nodes: Vec<DeltaNode>,
    pub edges: Vec<DeltaEdge>,
    pub paths: Vec<DeltaPath>,
    /// The query hit its row limit (the probe row came back).
    pub truncated: bool,
    /// Edges whose endpoint row was not found (unconstrained native edges,
    /// untrusted FKs): reported, never drawn as fabricated nodes (G35).
    pub unresolved_endpoints: Vec<String>,
    /// Mapping errors (mapped result mode): rows rejected and why.
    pub rejected_rows: Vec<(usize, String)>,
    /// Neighbour counts per edge type (count queries).
    pub counts: Vec<(TypeId, u64)>,
}

impl GraphDelta {
    pub fn merge(&mut self, other: GraphDelta) {
        self.nodes.extend(other.nodes);
        self.edges.extend(other.edges);
        self.paths.extend(other.paths);
        self.truncated |= other.truncated;
        self.unresolved_endpoints.extend(other.unresolved_endpoints);
        self.rejected_rows.extend(other.rejected_rows);
        self.counts.extend(other.counts);
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneNode {
    pub id: NodeIdentity,
    pub type_id: TypeId,
    pub caption: String,
    pub properties: Map<String, Value>,
    /// Expansions that introduced this node.
    pub provenance: BTreeSet<ExpansionId>,
    /// Explicitly added (search result, opened from the grid).
    pub root: bool,
    pub pinned: bool,
    pub hidden: bool,
    /// Last settled or pinned position, world coordinates.
    pub position: Option<(f32, f32)>,
    /// The record no longer exists (scene reopened after changes, G23).
    pub missing: bool,
    /// Neighbours known to exist but not loaded, per (edge type, direction
    /// is outgoing), from truncated expands.
    pub omitted: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SceneEdge {
    pub id: EdgeIdentity,
    pub type_id: TypeId,
    pub properties: Map<String, Value>,
    pub provenance: BTreeSet<ExpansionId>,
    pub hidden: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ExpansionKind {
    Search,
    Expand,
    Path,
    Pattern,
    /// Added from the grid / mapped result / reopened file.
    Import,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SceneStatus {
    Loading,
    Done,
    /// Done, but the limit was hit or caps stopped it.
    Partial,
    Cancelled,
    Failed,
    /// The connection dropped; the scene is kept, reconnect is explicit
    /// (G33).
    Disconnected,
}

/// One action that put things on the canvas.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Expansion {
    pub id: ExpansionId,
    pub kind: ExpansionKind,
    /// Human description ("Expand Customer #42 → PLACED, outgoing").
    pub description: String,
    /// The nodes it was started from.
    pub from: Vec<NodeIdentity>,
    pub status: SceneStatus,
    pub truncated: bool,
    /// Nodes/edges the caps kept out.
    pub dropped_nodes: usize,
    pub dropped_edges: usize,
    pub error: Option<String>,
    /// The SQL that ran (for the activity list and "open in tab").
    pub sql: Vec<String>,
}

/// Handed out by [`Scene::begin`]; results must come back with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestTicket {
    pub expansion: ExpansionId,
    pub epoch: u64,
    pub scope: SourceScope,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SceneError {
    #[error("this result belongs to an earlier request and was discarded")]
    Stale,
    #[error("this result belongs to another database and was discarded")]
    WrongScope,
    #[error("unknown expansion")]
    UnknownExpansion,
}

/// What [`Scene::apply`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyReport {
    pub added_nodes: usize,
    pub added_edges: usize,
    pub merged_nodes: usize,
    pub dropped_nodes: usize,
    pub dropped_edges: usize,
    pub soft_warning: bool,
}

/// Undoable scene actions (recorded as before-snapshots).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SceneCommand {
    Apply(ExpansionId),
    Collapse(ExpansionId),
    Remove,
    Hide,
    Show,
    Pin,
    Unpin,
    Move,
    Clear,
}

#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    nodes: BTreeMap<String, SceneNode>,
    node_order: Vec<String>,
    edges: BTreeMap<String, SceneEdge>,
    edge_order: Vec<String>,
    expansions: Vec<Expansion>,
    command: SceneCommand,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Scene {
    pub scope: SourceScope,
    nodes: BTreeMap<String, SceneNode>,
    /// Insertion order (stable layout seeding, deterministic export).
    node_order: Vec<String>,
    edges: BTreeMap<String, SceneEdge>,
    edge_order: Vec<String>,
    /// canonical node id → incident edge canonical ids.
    incident: HashMap<String, BTreeSet<String>>,
    expansions: Vec<Expansion>,
    next_expansion: ExpansionId,
    epoch: u64,
    pub node_cap: usize,
    pub edge_cap: usize,
    pub selection: BTreeSet<String>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
}

const UNDO_DEPTH: usize = 50;

impl Scene {
    pub fn new(scope: SourceScope) -> Self {
        Self {
            scope,
            nodes: BTreeMap::new(),
            node_order: Vec::new(),
            edges: BTreeMap::new(),
            edge_order: Vec::new(),
            incident: HashMap::new(),
            expansions: Vec::new(),
            next_expansion: 1,
            epoch: 0,
            node_cap: DEFAULT_SCENE_NODE_CAP,
            edge_cap: DEFAULT_SCENE_EDGE_CAP,
            selection: BTreeSet::new(),
            undo: Vec::new(),
            redo: Vec::new(),
        }
    }

    // ---- reading ----------------------------------------------------

    pub fn node(&self, id: &str) -> Option<&SceneNode> {
        self.nodes.get(id)
    }

    pub fn edge(&self, id: &str) -> Option<&SceneEdge> {
        self.edges.get(id)
    }

    /// Nodes in insertion order.
    pub fn nodes(&self) -> impl Iterator<Item = &SceneNode> {
        self.node_order.iter().filter_map(|k| self.nodes.get(k))
    }

    pub fn edges(&self) -> impl Iterator<Item = &SceneEdge> {
        self.edge_order.iter().filter_map(|k| self.edges.get(k))
    }

    pub fn visible_nodes(&self) -> impl Iterator<Item = &SceneNode> {
        self.nodes().filter(|n| !n.hidden)
    }

    /// Visible edges whose endpoints are both visible.
    pub fn visible_edges(&self) -> impl Iterator<Item = &SceneEdge> {
        self.edges().filter(|e| {
            !e.hidden
                && self
                    .nodes
                    .get(&e.id.source().canonical())
                    .is_some_and(|n| !n.hidden)
                && self
                    .nodes
                    .get(&e.id.target().canonical())
                    .is_some_and(|n| !n.hidden)
        })
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn expansions(&self) -> &[Expansion] {
        &self.expansions
    }

    pub fn expansion(&self, id: ExpansionId) -> Option<&Expansion> {
        self.expansions.iter().find(|e| e.id == id)
    }

    /// Edge ids touching a node.
    pub fn incident_edges(&self, node: &str) -> Vec<&SceneEdge> {
        self.incident
            .get(node)
            .map(|s| s.iter().filter_map(|e| self.edges.get(e)).collect())
            .unwrap_or_default()
    }

    /// Edges between the same pair of nodes in either direction, in stable
    /// order: the renderer offsets parallel edges by their index (G07).
    pub fn parallel_index(&self, edge: &str) -> (usize, usize) {
        let Some(e) = self.edges.get(edge) else {
            return (0, 1);
        };
        let (s, t) = (e.id.source().canonical(), e.id.target().canonical());
        let mut same: Vec<&String> = self
            .incident
            .get(&s)
            .into_iter()
            .flatten()
            .filter(|k| {
                self.edges.get(*k).is_some_and(|o| {
                    let (os, ot) = (o.id.source().canonical(), o.id.target().canonical());
                    (os == s && ot == t) || (os == t && ot == s)
                })
            })
            .collect();
        same.sort();
        let idx = same.iter().position(|k| *k == edge).unwrap_or(0);
        (idx, same.len().max(1))
    }

    /// Whether nodes or edges passed the soft warning thresholds.
    pub fn over_soft_limit(&self) -> bool {
        self.nodes.len() >= super::ir::SOFT_WARN_NODES
            || self.edges.len() >= super::ir::SOFT_WARN_EDGES
    }

    // ---- requests ---------------------------------------------------

    /// Start a request. The returned ticket must accompany its result.
    pub fn begin(
        &mut self,
        kind: ExpansionKind,
        description: impl Into<String>,
        from: Vec<NodeIdentity>,
    ) -> RequestTicket {
        let id = self.next_expansion;
        self.next_expansion += 1;
        self.expansions.push(Expansion {
            id,
            kind,
            description: description.into(),
            from,
            status: SceneStatus::Loading,
            truncated: false,
            dropped_nodes: 0,
            dropped_edges: 0,
            error: None,
            sql: Vec::new(),
        });
        RequestTicket {
            expansion: id,
            epoch: self.epoch,
            scope: self.scope.clone(),
        }
    }

    /// Switch database/connection: drop the scene's identity scope, reject
    /// every in-flight ticket (G11). The caller decides whether to clear.
    pub fn rescope(&mut self, scope: SourceScope) {
        self.epoch += 1;
        self.scope = scope;
        for e in &mut self.expansions {
            if e.status == SceneStatus::Loading {
                e.status = SceneStatus::Cancelled;
            }
        }
    }

    fn check(&self, ticket: &RequestTicket) -> Result<usize, SceneError> {
        if ticket.scope != self.scope {
            return Err(SceneError::WrongScope);
        }
        if ticket.epoch != self.epoch {
            return Err(SceneError::Stale);
        }
        let idx = self
            .expansions
            .iter()
            .position(|e| e.id == ticket.expansion)
            .ok_or(SceneError::UnknownExpansion)?;
        if self.expansions[idx].status != SceneStatus::Loading {
            return Err(SceneError::Stale);
        }
        Ok(idx)
    }

    pub fn record_sql(&mut self, ticket: &RequestTicket, sql: impl Into<String>) {
        if let Some(e) = self
            .expansions
            .iter_mut()
            .find(|e| e.id == ticket.expansion)
        {
            e.sql.push(sql.into());
        }
    }

    /// Cancel: any result that arrives later is discarded (G10).
    pub fn cancel(&mut self, ticket: &RequestTicket) {
        if let Some(e) = self
            .expansions
            .iter_mut()
            .find(|e| e.id == ticket.expansion && e.status == SceneStatus::Loading)
        {
            e.status = SceneStatus::Cancelled;
        }
    }

    /// The request failed: the scene is untouched (G19).
    pub fn fail(&mut self, ticket: &RequestTicket, error: impl Into<String>) {
        if let Ok(idx) = self.check(ticket) {
            let e = &mut self.expansions[idx];
            e.status = SceneStatus::Failed;
            e.error = Some(error.into());
        }
    }

    /// The connection dropped: every loading request is marked, the scene is
    /// kept (G33).
    pub fn disconnected(&mut self) {
        for e in &mut self.expansions {
            if e.status == SceneStatus::Loading {
                e.status = SceneStatus::Disconnected;
            }
        }
    }

    /// Merge a result in. Nodes already present keep their position and
    /// gain this expansion in their provenance (G06); nothing is reset.
    pub fn apply(
        &mut self,
        ticket: &RequestTicket,
        delta: GraphDelta,
        root: bool,
    ) -> Result<ApplyReport, SceneError> {
        let idx = self.check(ticket)?;
        self.push_undo(SceneCommand::Apply(ticket.expansion));
        let exp_id = ticket.expansion;
        let mut report = ApplyReport::default();
        for n in delta.nodes {
            if n.id.scope != self.scope {
                continue;
            }
            let key = n.id.canonical();
            if let Some(existing) = self.nodes.get_mut(&key) {
                existing.provenance.insert(exp_id);
                existing.root |= root;
                existing.missing = false;
                for (k, v) in n.properties {
                    existing.properties.insert(k, v);
                }
                report.merged_nodes += 1;
                continue;
            }
            if self.nodes.len() >= self.node_cap {
                report.dropped_nodes += 1;
                continue;
            }
            self.node_order.push(key.clone());
            self.nodes.insert(
                key,
                SceneNode {
                    id: n.id,
                    type_id: n.type_id,
                    caption: n.caption,
                    properties: n.properties,
                    provenance: BTreeSet::from([exp_id]),
                    root,
                    pinned: false,
                    hidden: false,
                    position: None,
                    missing: false,
                    omitted: BTreeMap::new(),
                },
            );
            report.added_nodes += 1;
        }
        for e in delta.edges {
            let key = e.id.canonical();
            let (s, t) = (e.id.source().canonical(), e.id.target().canonical());
            if !self.nodes.contains_key(&s) || !self.nodes.contains_key(&t) {
                // An endpoint was capped out or never arrived: the edge is
                // not drawn to nowhere.
                report.dropped_edges += 1;
                continue;
            }
            if let Some(existing) = self.edges.get_mut(&key) {
                existing.provenance.insert(exp_id);
                continue;
            }
            if self.edges.len() >= self.edge_cap {
                report.dropped_edges += 1;
                continue;
            }
            self.incident.entry(s).or_default().insert(key.clone());
            self.incident.entry(t).or_default().insert(key.clone());
            self.edge_order.push(key.clone());
            self.edges.insert(
                key,
                SceneEdge {
                    id: e.id,
                    type_id: e.type_id,
                    properties: e.properties,
                    provenance: BTreeSet::from([exp_id]),
                    hidden: false,
                },
            );
            report.added_edges += 1;
        }
        report.soft_warning = self.over_soft_limit();
        let exp = &mut self.expansions[idx];
        exp.truncated = delta.truncated || report.dropped_nodes > 0 || report.dropped_edges > 0;
        exp.dropped_nodes = report.dropped_nodes;
        exp.dropped_edges = report.dropped_edges;
        exp.status = if exp.truncated {
            SceneStatus::Partial
        } else {
            SceneStatus::Done
        };
        Ok(report)
    }

    /// Fill in nodes that arrived bare (a path query returns keys only):
    /// rows for nodes already on the canvas replace their key caption and
    /// add their properties. Provenance and undo are untouched, and nodes
    /// not on the canvas are ignored. Returns how many nodes changed.
    pub fn hydrate(&mut self, nodes: Vec<DeltaNode>) -> usize {
        let mut changed = 0;
        for n in nodes {
            if n.id.scope != self.scope {
                continue;
            }
            let Some(existing) = self.nodes.get_mut(&n.id.canonical()) else {
                continue;
            };
            if existing.caption != n.caption {
                existing.caption = n.caption;
            }
            for (k, v) in n.properties {
                existing.properties.insert(k, v);
            }
            changed += 1;
        }
        changed
    }

    /// Nodes with no properties yet (they arrived as keys only).
    pub fn bare_nodes(&self) -> Vec<&SceneNode> {
        self.node_order
            .iter()
            .filter_map(|k| self.nodes.get(k))
            .filter(|n| n.properties.is_empty() && !n.missing)
            .collect()
    }

    /// Record "N more neighbours over `edge_type`" on a node after a
    /// truncated expand.
    pub fn set_omitted(&mut self, node: &str, edge_type: &str, more: u64) {
        if let Some(n) = self.nodes.get_mut(node) {
            n.omitted.insert(edge_type.to_string(), more);
        }
    }

    // ---- scene actions ----------------------------------------------

    /// Undo an expansion: drop its provenance everywhere, then remove the
    /// elements nothing else keeps (another expansion, root, pin,
    /// selection). Shared nodes stay (G08).
    pub fn collapse(&mut self, expansion: ExpansionId) -> Result<usize, SceneError> {
        if !self.expansions.iter().any(|e| e.id == expansion) {
            return Err(SceneError::UnknownExpansion);
        }
        self.push_undo(SceneCommand::Collapse(expansion));
        for e in self.edges.values_mut() {
            e.provenance.remove(&expansion);
        }
        let mut doomed = Vec::new();
        for (k, n) in self.nodes.iter_mut() {
            n.provenance.remove(&expansion);
            if n.provenance.is_empty() && !n.root && !n.pinned && !self.selection.contains(k) {
                doomed.push(k.clone());
            }
        }
        let orphan_edges: Vec<String> = self
            .edges
            .iter()
            .filter(|(_, e)| e.provenance.is_empty())
            .map(|(k, _)| k.clone())
            .collect();
        for k in orphan_edges {
            self.drop_edge(&k);
        }
        let removed = doomed.len();
        for k in doomed {
            self.drop_node(&k);
        }
        self.expansions.retain(|e| e.id != expansion);
        Ok(removed)
    }

    /// Take nodes off the canvas (not the database). Their edges go too.
    pub fn remove(&mut self, ids: &[String]) {
        self.push_undo(SceneCommand::Remove);
        for k in ids {
            self.drop_node(k);
            self.selection.remove(k);
        }
    }

    pub fn set_hidden(&mut self, ids: &[String], hidden: bool) {
        self.push_undo(if hidden {
            SceneCommand::Hide
        } else {
            SceneCommand::Show
        });
        for k in ids {
            if let Some(n) = self.nodes.get_mut(k) {
                n.hidden = hidden;
            } else if let Some(e) = self.edges.get_mut(k) {
                e.hidden = hidden;
            }
        }
    }

    /// Scene filter: hide every node of a type (or show it again).
    pub fn set_type_hidden(&mut self, type_id: &TypeId, hidden: bool) {
        let ids: Vec<String> = self
            .nodes
            .iter()
            .filter(|(_, n)| &n.type_id == type_id)
            .map(|(k, _)| k.clone())
            .collect();
        let edge_ids: Vec<String> = self
            .edges
            .iter()
            .filter(|(_, e)| &e.type_id == type_id)
            .map(|(k, _)| k.clone())
            .collect();
        let all: Vec<String> = ids.into_iter().chain(edge_ids).collect();
        self.set_hidden(&all, hidden);
    }

    pub fn show_all(&mut self) {
        self.push_undo(SceneCommand::Show);
        for n in self.nodes.values_mut() {
            n.hidden = false;
        }
        for e in self.edges.values_mut() {
            e.hidden = false;
        }
    }

    pub fn set_pinned(&mut self, ids: &[String], pinned: bool) {
        self.push_undo(if pinned {
            SceneCommand::Pin
        } else {
            SceneCommand::Unpin
        });
        for k in ids {
            if let Some(n) = self.nodes.get_mut(k) {
                n.pinned = pinned;
            }
        }
    }

    /// Store positions after a drag (`undoable`) or after layout settles
    /// (not undoable).
    pub fn set_positions(&mut self, positions: &[(String, (f32, f32))], undoable: bool) {
        if undoable {
            self.push_undo(SceneCommand::Move);
        }
        for (k, p) in positions {
            if let Some(n) = self.nodes.get_mut(k) {
                n.position = Some(*p);
            }
        }
    }

    pub fn mark_missing(&mut self, ids: &[String]) {
        for k in ids {
            if let Some(n) = self.nodes.get_mut(k) {
                n.missing = true;
            }
        }
    }

    pub fn clear(&mut self) {
        self.push_undo(SceneCommand::Clear);
        self.nodes.clear();
        self.node_order.clear();
        self.edges.clear();
        self.edge_order.clear();
        self.incident.clear();
        self.expansions.clear();
        self.selection.clear();
    }

    fn drop_edge(&mut self, k: &str) {
        if let Some(e) = self.edges.remove(k) {
            for end in [e.id.source().canonical(), e.id.target().canonical()] {
                if let Some(set) = self.incident.get_mut(&end) {
                    set.remove(k);
                }
            }
            self.edge_order.retain(|x| x != k);
        }
    }

    fn drop_node(&mut self, k: &str) {
        let edges: Vec<String> = self
            .incident
            .get(k)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default();
        for e in edges {
            self.drop_edge(&e);
        }
        self.incident.remove(k);
        if self.nodes.remove(k).is_some() {
            self.node_order.retain(|x| x != k);
        }
    }

    // ---- undo / redo ------------------------------------------------

    fn snapshot(&self, command: SceneCommand) -> Snapshot {
        Snapshot {
            nodes: self.nodes.clone(),
            node_order: self.node_order.clone(),
            edges: self.edges.clone(),
            edge_order: self.edge_order.clone(),
            expansions: self.expansions.clone(),
            command,
        }
    }

    fn push_undo(&mut self, command: SceneCommand) {
        let s = self.snapshot(command);
        self.undo.push(s);
        if self.undo.len() > UNDO_DEPTH {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn restore(&mut self, s: Snapshot) {
        self.nodes = s.nodes;
        self.node_order = s.node_order;
        self.edges = s.edges;
        self.edge_order = s.edge_order;
        self.expansions = s.expansions;
        self.incident.clear();
        for (k, e) in &self.edges {
            self.incident
                .entry(e.id.source().canonical())
                .or_default()
                .insert(k.clone());
            self.incident
                .entry(e.id.target().canonical())
                .or_default()
                .insert(k.clone());
        }
        self.selection.retain(|k| self.nodes.contains_key(k));
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> Option<SceneCommand> {
        let s = self.undo.pop()?;
        let cmd = s.command.clone();
        let current = self.snapshot(cmd.clone());
        self.redo.push(current);
        self.restore(s);
        Some(cmd)
    }

    pub fn redo(&mut self) -> Option<SceneCommand> {
        let s = self.redo.pop()?;
        let cmd = s.command.clone();
        let current = self.snapshot(cmd.clone());
        self.undo.push(current);
        self.restore(s);
        Some(cmd)
    }
}

#[cfg(test)]
#[path = "scene_tests.rs"]
mod tests;
