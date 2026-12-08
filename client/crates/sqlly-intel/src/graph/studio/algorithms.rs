//! Client-side graph algorithms over the loaded scene (spec §10): BFS,
//! Dijkstra (non-negative weights only, G22), connected and strongly
//! connected components, degree, PageRank, community detection and cycle
//! detection. Every result states its scope (visible, loaded, bounded
//! database traversal) so a missing path in a subgraph is never read as
//! "no path in the database" (G21). Owned by slice S3.
//!
//! Everything works on a [`GraphView`], a snapshot of the scene's visible
//! or loaded elements. Algorithms are bounded by [`AlgorithmLimits`]
//! (node count, iterations, a cancel flag) and say when they stopped early.
//! No threads and no clocks: the app runs them off the UI thread and
//! cancels through the flag.

use super::ir::Direction;
use super::scene::{Scene, SceneEdge};
use super::schema::TypeId;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BinaryHeap, HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

/// What an algorithm result covers. The first two are computed here from
/// the scene; the last two are reserved for database-backed results (path
/// queries) so the UI labels every result the same way.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AlgorithmScope {
    /// Nodes and edges currently shown (hidden ones excluded).
    Visible,
    /// Everything loaded into the scene, hidden or not.
    Loaded,
    /// A bounded traversal in the database (depth/row limits applied).
    BoundedDatabase,
    /// The complete dataset, verified (only when the caller knows it).
    VerifiedFull,
}

impl AlgorithmScope {
    fn noun(self) -> &'static str {
        match self {
            AlgorithmScope::Visible => "visible",
            AlgorithmScope::Loaded => "loaded",
            AlgorithmScope::BoundedDatabase => "traversed",
            AlgorithmScope::VerifiedFull => "",
        }
    }
}

#[derive(Debug, Clone, PartialEq, thiserror::Error)]
pub enum AlgorithmError {
    #[error("database-backed scopes are not computed from the scene")]
    UnsupportedScope,
    #[error("node {0} is not in the analysed graph")]
    UnknownNode(String),
    #[error("edge {edge} has a negative weight ({value}); Dijkstra needs non-negative weights")]
    NegativeWeight { edge: String, value: f64 },
    #[error("edge {edge} has no numeric value for weight property {property}")]
    MissingWeight { edge: String, property: String },
    #[error("edge {edge} has a non-finite weight")]
    InvalidWeight { edge: String },
    #[error(
        "the graph has {nodes} nodes, more than the {max} this algorithm is allowed to analyse"
    )]
    TooLarge { nodes: usize, max: usize },
}

/// Why a bounded algorithm returned before finishing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum StopReason {
    NodeLimit,
    IterationLimit,
    CycleLimit,
    Cancelled,
}

/// Resource bounds for one run. Global algorithms refuse graphs larger than
/// `max_nodes`; traversals stop after settling `max_nodes` nodes.
#[derive(Debug, Clone)]
pub struct AlgorithmLimits {
    pub max_nodes: usize,
    pub max_iterations: u32,
    /// Set from another thread (or between wasm ticks) to stop early.
    pub cancel: Option<Arc<AtomicBool>>,
}

impl Default for AlgorithmLimits {
    fn default() -> Self {
        Self {
            max_nodes: super::ir::DEFAULT_SCENE_NODE_CAP,
            max_iterations: 100,
            cancel: None,
        }
    }
}

impl AlgorithmLimits {
    fn cancelled(&self) -> bool {
        self.cancel
            .as_ref()
            .is_some_and(|c| c.load(AtomicOrdering::Relaxed))
    }

    fn check_size(&self, view: &GraphView<'_>) -> Result<(), AlgorithmError> {
        if view.node_count() > self.max_nodes {
            return Err(AlgorithmError::TooLarge {
                nodes: view.node_count(),
                max: self.max_nodes,
            });
        }
        Ok(())
    }
}

/// Which edges a traversal follows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraversalOptions {
    /// `Outgoing` follows stored direction, `Incoming` reverses it, `Both`
    /// ignores direction.
    pub direction: Direction,
    /// Only these edge types (empty = all).
    pub edge_types: Vec<TypeId>,
}

impl Default for TraversalOptions {
    fn default() -> Self {
        Self {
            direction: Direction::Outgoing,
            edge_types: Vec::new(),
        }
    }
}

impl TraversalOptions {
    pub fn undirected() -> Self {
        Self {
            direction: Direction::Both,
            edge_types: Vec::new(),
        }
    }

    fn allows(&self, t: &TypeId) -> bool {
        self.edge_types.is_empty() || self.edge_types.contains(t)
    }
}

/// One edge of a [`GraphView`].
#[derive(Debug, Clone)]
pub struct ViewEdge<'a> {
    pub id: String,
    pub type_id: TypeId,
    pub source: usize,
    pub target: usize,
    pub properties: &'a Map<String, Value>,
}

/// A read-only snapshot of the scene for one algorithm run, in scene
/// insertion order (so results are deterministic).
#[derive(Debug, Clone)]
pub struct GraphView<'a> {
    pub scope: AlgorithmScope,
    nodes: Vec<String>,
    index: HashMap<String, usize>,
    edges: Vec<ViewEdge<'a>>,
}

impl<'a> GraphView<'a> {
    /// The visible or loaded part of `scene`. Database scopes are an error:
    /// those results come from path queries, not from the scene.
    pub fn from_scene(scene: &'a Scene, scope: AlgorithmScope) -> Result<Self, AlgorithmError> {
        let (nodes, edges): (Vec<String>, Vec<&'a SceneEdge>) = match scope {
            AlgorithmScope::Visible => (
                scene.visible_nodes().map(|n| n.id.canonical()).collect(),
                scene.visible_edges().collect(),
            ),
            AlgorithmScope::Loaded => (
                scene.nodes().map(|n| n.id.canonical()).collect(),
                scene.edges().collect(),
            ),
            AlgorithmScope::BoundedDatabase | AlgorithmScope::VerifiedFull => {
                return Err(AlgorithmError::UnsupportedScope);
            }
        };
        let index: HashMap<String, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, k)| (k.clone(), i))
            .collect();
        let edges = edges
            .into_iter()
            .filter_map(|e| {
                let s = *index.get(&e.id.source().canonical())?;
                let t = *index.get(&e.id.target().canonical())?;
                Some(ViewEdge {
                    id: e.id.canonical(),
                    type_id: e.type_id.clone(),
                    source: s,
                    target: t,
                    properties: &e.properties,
                })
            })
            .collect();
        Ok(Self {
            scope,
            nodes,
            index,
            edges,
        })
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    pub fn node_ids(&self) -> &[String] {
        &self.nodes
    }

    pub fn edges(&self) -> &[ViewEdge<'a>] {
        &self.edges
    }

    pub fn index_of(&self, id: &str) -> Option<usize> {
        self.index.get(id).copied()
    }

    fn require(&self, id: &str) -> Result<usize, AlgorithmError> {
        self.index_of(id)
            .ok_or_else(|| AlgorithmError::UnknownNode(id.to_string()))
    }

    /// Adjacency as (neighbour, edge index), in edge order, honouring the
    /// direction and type filter. Self-loops are kept once.
    fn adjacency(&self, opts: &TraversalOptions) -> Vec<Vec<(usize, usize)>> {
        let mut adj = vec![Vec::new(); self.nodes.len()];
        for (i, e) in self.edges.iter().enumerate() {
            if !opts.allows(&e.type_id) {
                continue;
            }
            match opts.direction {
                Direction::Outgoing => adj[e.source].push((e.target, i)),
                Direction::Incoming => adj[e.target].push((e.source, i)),
                Direction::Both => {
                    adj[e.source].push((e.target, i));
                    if e.source != e.target {
                        adj[e.target].push((e.source, i));
                    }
                }
            }
        }
        adj
    }

    fn filtered_edge_count(&self, opts: &TraversalOptions) -> usize {
        self.edges
            .iter()
            .filter(|e| opts.allows(&e.type_id))
            .count()
    }
}

/// Every algorithm result: the value plus what it covered and whether it
/// finished.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlgorithmResult<T> {
    pub scope: AlgorithmScope,
    pub nodes_analyzed: usize,
    pub edges_analyzed: usize,
    pub stopped_early: Option<StopReason>,
    pub value: T,
}

impl<T> AlgorithmResult<T> {
    fn new(view: &GraphView<'_>, edges: usize, value: T) -> Self {
        Self {
            scope: view.scope,
            nodes_analyzed: view.node_count(),
            edges_analyzed: edges,
            stopped_early: None,
            value,
        }
    }

    fn stopped(mut self, reason: Option<StopReason>) -> Self {
        self.stopped_early = reason;
        self
    }

    /// What the result does and does not prove, for the results panel
    /// ("Computed on the 312 loaded nodes; the database may have more
    /// paths.").
    pub fn caveat(&self) -> String {
        let mut s = scope_sentence(self.scope, self.nodes_analyzed);
        s.push_str(&stop_sentence(self.stopped_early));
        s
    }
}

fn plural(n: usize, one: &str) -> String {
    if n == 1 {
        format!("1 {one}")
    } else {
        format!("{n} {one}s")
    }
}

fn scope_sentence(scope: AlgorithmScope, nodes: usize) -> String {
    match scope {
        AlgorithmScope::Visible => format!(
            "Computed on the {} visible {}; hidden and unloaded records may change the result.",
            nodes,
            if nodes == 1 { "node" } else { "nodes" }
        ),
        AlgorithmScope::Loaded => format!(
            "Computed on the {} loaded {}; the database may have more paths.",
            nodes,
            if nodes == 1 { "node" } else { "nodes" }
        ),
        AlgorithmScope::BoundedDatabase => format!(
            "Computed by a bounded database traversal over {}; records beyond the bounds are not included.",
            plural(nodes, "node")
        ),
        AlgorithmScope::VerifiedFull => {
            format!("Computed on the full dataset ({}).", plural(nodes, "node"))
        }
    }
}

fn stop_sentence(reason: Option<StopReason>) -> String {
    match reason {
        None => String::new(),
        Some(StopReason::NodeLimit) => " Stopped early at the node limit.".into(),
        Some(StopReason::IterationLimit) => {
            " Stopped at the iteration limit before converging.".into()
        }
        Some(StopReason::CycleLimit) => " More cycles exist than were listed.".into(),
        Some(StopReason::Cancelled) => " Cancelled; the result is partial.".into(),
    }
}

// ---- paths ---------------------------------------------------------------

/// An ordered path (or cycle: then `edges.len() == nodes.len()` and the last
/// edge returns to the first node). Node and edge ids are canonical.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Path {
    pub nodes: Vec<String>,
    pub edges: Vec<String>,
    /// Hops for BFS, summed weight for Dijkstra.
    pub cost: f64,
}

impl AlgorithmResult<Option<Path>> {
    /// The caveat for a path search. "No path" is always limited to the
    /// scope (G21); only a verified full dataset may say there is none.
    pub fn path_caveat(&self) -> String {
        let mut s = match (&self.value, self.scope) {
            (Some(_), _) => scope_sentence(self.scope, self.nodes_analyzed),
            (None, AlgorithmScope::VerifiedFull) => {
                "No path exists in the full dataset.".to_string()
            }
            (None, scope) => format!(
                "No path among the {} {} {}. This does not mean the database has no path.",
                self.nodes_analyzed,
                scope.noun(),
                if self.nodes_analyzed == 1 {
                    "node"
                } else {
                    "nodes"
                }
            ),
        };
        s.push_str(&stop_sentence(self.stopped_early));
        s
    }
}

fn build_path(
    view: &GraphView<'_>,
    prev: &[Option<(usize, usize)>],
    from: usize,
    to: usize,
    cost: f64,
) -> Path {
    let mut nodes = vec![to];
    let mut edges = Vec::new();
    let mut at = to;
    while at != from {
        let (p, e) = prev[at].expect("reached nodes have a predecessor");
        edges.push(e);
        nodes.push(p);
        at = p;
    }
    nodes.reverse();
    edges.reverse();
    Path {
        nodes: nodes.into_iter().map(|i| view.nodes[i].clone()).collect(),
        edges: edges
            .into_iter()
            .map(|i| view.edges[i].id.clone())
            .collect(),
        cost,
    }
}

/// Minimum-hop path by BFS. Ties go to the edge that comes first in scene
/// order, so the same scene always yields the same path.
pub fn shortest_path_bfs(
    view: &GraphView<'_>,
    from: &str,
    to: &str,
    opts: &TraversalOptions,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Option<Path>>, AlgorithmError> {
    let s = view.require(from)?;
    let t = view.require(to)?;
    let adj = view.adjacency(opts);
    let edges = view.filtered_edge_count(opts);
    if s == t {
        let path = Path {
            nodes: vec![view.nodes[s].clone()],
            edges: Vec::new(),
            cost: 0.0,
        };
        return Ok(AlgorithmResult::new(view, edges, Some(path)));
    }
    let mut prev: Vec<Option<(usize, usize)>> = vec![None; view.node_count()];
    let mut seen = vec![false; view.node_count()];
    let mut dist = vec![0usize; view.node_count()];
    seen[s] = true;
    let mut queue = VecDeque::from([s]);
    let mut settled = 0usize;
    let mut stop = None;
    while let Some(u) = queue.pop_front() {
        settled += 1;
        if settled > limits.max_nodes {
            stop = Some(StopReason::NodeLimit);
            break;
        }
        if limits.cancelled() {
            stop = Some(StopReason::Cancelled);
            break;
        }
        for &(v, e) in &adj[u] {
            if seen[v] {
                continue;
            }
            seen[v] = true;
            prev[v] = Some((u, e));
            dist[v] = dist[u] + 1;
            if v == t {
                let path = build_path(view, &prev, s, t, dist[t] as f64);
                return Ok(AlgorithmResult::new(view, edges, Some(path)));
            }
            queue.push_back(v);
        }
    }
    Ok(AlgorithmResult::new(view, edges, None).stopped(stop))
}

/// What Dijkstra does with an edge that has no usable weight.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum MissingWeightPolicy {
    /// Leave the edge out of the search.
    SkipEdge,
    /// Use this weight instead (must be non-negative).
    Default(f64),
    /// Refuse to run.
    Error,
}

/// The numeric edge property Dijkstra minimises.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WeightSpec {
    pub property: String,
    pub missing: MissingWeightPolicy,
}

fn numeric(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        Value::Bool(_) | Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

/// Edge weights for the filtered edges, validated up front: a negative or
/// non-finite weight anywhere is an error before any search runs (G22).
/// `None` means the edge is skipped.
fn edge_weights(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    spec: &WeightSpec,
) -> Result<Vec<Option<f64>>, AlgorithmError> {
    if let MissingWeightPolicy::Default(w) = spec.missing
        && (!w.is_finite() || w < 0.0)
    {
        return Err(AlgorithmError::NegativeWeight {
            edge: "(default weight)".into(),
            value: w,
        });
    }
    view.edges
        .iter()
        .map(|e| {
            if !opts.allows(&e.type_id) {
                return Ok(None);
            }
            let w = e.properties.get(&spec.property).and_then(numeric);
            match (w, spec.missing) {
                (Some(w), _) if !w.is_finite() => {
                    Err(AlgorithmError::InvalidWeight { edge: e.id.clone() })
                }
                (Some(w), _) if w < 0.0 => Err(AlgorithmError::NegativeWeight {
                    edge: e.id.clone(),
                    value: w,
                }),
                (Some(w), _) => Ok(Some(w)),
                (None, MissingWeightPolicy::SkipEdge) => Ok(None),
                (None, MissingWeightPolicy::Default(d)) => Ok(Some(d)),
                (None, MissingWeightPolicy::Error) => Err(AlgorithmError::MissingWeight {
                    edge: e.id.clone(),
                    property: spec.property.clone(),
                }),
            }
        })
        .collect()
}

#[derive(PartialEq)]
struct HeapItem {
    cost: f64,
    node: usize,
}

impl Eq for HeapItem {}

impl Ord for HeapItem {
    fn cmp(&self, other: &Self) -> Ordering {
        // Min-heap on cost, then on node index for determinism.
        other
            .cost
            .total_cmp(&self.cost)
            .then_with(|| other.node.cmp(&self.node))
    }
}

impl PartialOrd for HeapItem {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Cheapest path by Dijkstra over an explicit numeric weight property.
/// Negative weights are rejected (G22), never silently clamped.
pub fn shortest_path_dijkstra(
    view: &GraphView<'_>,
    from: &str,
    to: &str,
    opts: &TraversalOptions,
    weight: &WeightSpec,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Option<Path>>, AlgorithmError> {
    let s = view.require(from)?;
    let t = view.require(to)?;
    let weights = edge_weights(view, opts, weight)?;
    let adj = view.adjacency(opts);
    let edges = weights.iter().filter(|w| w.is_some()).count();
    let n = view.node_count();
    let mut dist = vec![f64::INFINITY; n];
    let mut prev: Vec<Option<(usize, usize)>> = vec![None; n];
    let mut done = vec![false; n];
    dist[s] = 0.0;
    let mut heap = BinaryHeap::from([HeapItem { cost: 0.0, node: s }]);
    let mut settled = 0usize;
    let mut stop = None;
    while let Some(HeapItem { cost, node: u }) = heap.pop() {
        if done[u] {
            continue;
        }
        done[u] = true;
        if u == t {
            let path = build_path(view, &prev, s, t, cost);
            return Ok(AlgorithmResult::new(view, edges, Some(path)));
        }
        settled += 1;
        if settled > limits.max_nodes {
            stop = Some(StopReason::NodeLimit);
            break;
        }
        if limits.cancelled() {
            stop = Some(StopReason::Cancelled);
            break;
        }
        for &(v, e) in &adj[u] {
            let Some(w) = weights[e] else { continue };
            let nd = cost + w;
            if nd < dist[v] {
                dist[v] = nd;
                prev[v] = Some((u, e));
                heap.push(HeapItem { cost: nd, node: v });
            }
        }
    }
    Ok(AlgorithmResult::new(view, edges, None).stopped(stop))
}

// ---- components ------------------------------------------------------------

/// Groups of node ids, largest first (ties by first member's scene order).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Components {
    pub groups: Vec<Vec<String>>,
}

impl Components {
    /// Index into `groups` of the component holding `node`.
    pub fn component_of(&self, node: &str) -> Option<usize> {
        self.groups.iter().position(|g| g.iter().any(|n| n == node))
    }

    fn from_labels(view: &GraphView<'_>, labels: &[usize]) -> Self {
        let mut by_label: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (i, &l) in labels.iter().enumerate() {
            by_label.entry(l).or_default().push(i);
        }
        let mut groups: Vec<Vec<usize>> = by_label.into_values().collect();
        groups.sort_by(|a, b| b.len().cmp(&a.len()).then(a[0].cmp(&b[0])));
        Self {
            groups: groups
                .into_iter()
                .map(|g| g.into_iter().map(|i| view.nodes[i].clone()).collect())
                .collect(),
        }
    }
}

/// Connected components. With `Direction::Both` direction is ignored (weak
/// components); with a directed option the groups are mutually reachable
/// sets, i.e. [`strongly_connected_components`].
pub fn connected_components(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Components>, AlgorithmError> {
    if opts.direction != Direction::Both {
        return strongly_connected_components(view, opts, limits);
    }
    limits.check_size(view)?;
    let n = view.node_count();
    let mut parent: Vec<usize> = (0..n).collect();
    fn find(p: &mut [usize], mut x: usize) -> usize {
        while p[x] != x {
            p[x] = p[p[x]];
            x = p[x];
        }
        x
    }
    let mut edges = 0;
    for e in &view.edges {
        if !opts.allows(&e.type_id) {
            continue;
        }
        edges += 1;
        let (a, b) = (find(&mut parent, e.source), find(&mut parent, e.target));
        if a != b {
            let (lo, hi) = if a < b { (a, b) } else { (b, a) };
            parent[hi] = lo;
        }
    }
    let labels: Vec<usize> = (0..n).map(|i| find(&mut parent, i)).collect();
    Ok(AlgorithmResult::new(
        view,
        edges,
        Components::from_labels(view, &labels),
    ))
}

/// Tarjan's strongly connected components, iterative (deep chains of
/// thousands of nodes do not overflow the stack).
pub fn strongly_connected_components(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Components>, AlgorithmError> {
    limits.check_size(view)?;
    let adj = view.adjacency(opts);
    let labels = tarjan(&adj);
    Ok(AlgorithmResult::new(
        view,
        view.filtered_edge_count(opts),
        Components::from_labels(view, &labels),
    ))
}

/// Component label per node (labels are arbitrary but deterministic).
fn tarjan(adj: &[Vec<(usize, usize)>]) -> Vec<usize> {
    const UNSET: usize = usize::MAX;
    let n = adj.len();
    let mut index = vec![UNSET; n];
    let mut low = vec![0usize; n];
    let mut on_stack = vec![false; n];
    let mut stack = Vec::new();
    let mut label = vec![UNSET; n];
    let mut next = 0usize;
    let mut comp = 0usize;
    // Call stack frames: (node, next adjacency position).
    let mut frames: Vec<(usize, usize)> = Vec::new();
    for root in 0..n {
        if index[root] != UNSET {
            continue;
        }
        frames.push((root, 0));
        index[root] = next;
        low[root] = next;
        next += 1;
        stack.push(root);
        on_stack[root] = true;
        while let Some(&mut (v, ref mut pos)) = frames.last_mut() {
            if let Some(&(w, _)) = adj[v].get(*pos) {
                *pos += 1;
                if index[w] == UNSET {
                    index[w] = next;
                    low[w] = next;
                    next += 1;
                    stack.push(w);
                    on_stack[w] = true;
                    frames.push((w, 0));
                } else if on_stack[w] {
                    low[v] = low[v].min(index[w]);
                }
                continue;
            }
            frames.pop();
            if let Some(&(parent, _)) = frames.last() {
                low[parent] = low[parent].min(low[v]);
            }
            if low[v] == index[v] {
                while let Some(w) = stack.pop() {
                    on_stack[w] = false;
                    label[w] = comp;
                    if w == v {
                        break;
                    }
                }
                comp += 1;
            }
        }
    }
    label
}

// ---- centrality ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DegreeEntry {
    pub node: String,
    pub in_degree: usize,
    pub out_degree: usize,
    /// `in + out` (a self-loop counts once in each).
    pub total: usize,
    /// `total / (2 (n - 1))`, 0 for a single node.
    pub normalized: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DegreeKind {
    In,
    Out,
    Total,
}

/// Degree centrality per node in scene order. Only the edge-type filter of
/// `opts` applies; in/out are always counted by stored direction.
pub fn degree_centrality(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Vec<DegreeEntry>>, AlgorithmError> {
    limits.check_size(view)?;
    let n = view.node_count();
    let mut inn = vec![0usize; n];
    let mut out = vec![0usize; n];
    for e in view.edges.iter().filter(|e| opts.allows(&e.type_id)) {
        out[e.source] += 1;
        inn[e.target] += 1;
    }
    let denom = if n > 1 { 2.0 * (n - 1) as f64 } else { 1.0 };
    let entries = (0..n)
        .map(|i| DegreeEntry {
            node: view.nodes[i].clone(),
            in_degree: inn[i],
            out_degree: out[i],
            total: inn[i] + out[i],
            normalized: if n > 1 {
                (inn[i] + out[i]) as f64 / denom
            } else {
                0.0
            },
        })
        .collect();
    Ok(AlgorithmResult::new(
        view,
        view.filtered_edge_count(opts),
        entries,
    ))
}

/// The `k` highest entries by `kind`, ties in scene order.
pub fn top_degree(entries: &[DegreeEntry], kind: DegreeKind, k: usize) -> Vec<&DegreeEntry> {
    let key = |e: &DegreeEntry| match kind {
        DegreeKind::In => e.in_degree,
        DegreeKind::Out => e.out_degree,
        DegreeKind::Total => e.total,
    };
    let mut sorted: Vec<&DegreeEntry> = entries.iter().collect();
    sorted.sort_by_key(|e| std::cmp::Reverse(key(e)));
    sorted.truncate(k);
    sorted
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PageRankParams {
    pub damping: f64,
    /// Stop when the L1 change between iterations drops below this.
    pub tolerance: f64,
}

impl Default for PageRankParams {
    fn default() -> Self {
        Self {
            damping: 0.85,
            tolerance: 1e-6,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageRank {
    /// (node, score) in scene order; scores sum to 1.
    pub scores: Vec<(String, f64)>,
    pub iterations: u32,
    pub converged: bool,
}

/// PageRank by power iteration, at most `limits.max_iterations` rounds.
/// Dangling nodes spread their rank uniformly. `Direction::Both` treats
/// every edge as two directed links.
pub fn pagerank(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    params: &PageRankParams,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<PageRank>, AlgorithmError> {
    limits.check_size(view)?;
    let n = view.node_count();
    let edges = view.filtered_edge_count(opts);
    if n == 0 {
        let pr = PageRank {
            scores: Vec::new(),
            iterations: 0,
            converged: true,
        };
        return Ok(AlgorithmResult::new(view, edges, pr));
    }
    let adj = view.adjacency(opts);
    let d = params.damping.clamp(0.0, 1.0);
    let nf = n as f64;
    let mut rank = vec![1.0 / nf; n];
    let mut next = vec![0.0; n];
    let mut iterations = 0;
    let mut converged = false;
    let mut stop = None;
    while iterations < limits.max_iterations {
        if limits.cancelled() {
            stop = Some(StopReason::Cancelled);
            break;
        }
        iterations += 1;
        let dangling: f64 = (0..n).filter(|&i| adj[i].is_empty()).map(|i| rank[i]).sum();
        let base = (1.0 - d) / nf + d * dangling / nf;
        next.iter_mut().for_each(|x| *x = base);
        for u in 0..n {
            if adj[u].is_empty() {
                continue;
            }
            let share = d * rank[u] / adj[u].len() as f64;
            for &(v, _) in &adj[u] {
                next[v] += share;
            }
        }
        let delta: f64 = rank.iter().zip(&next).map(|(a, b)| (a - b).abs()).sum();
        std::mem::swap(&mut rank, &mut next);
        if delta < params.tolerance {
            converged = true;
            break;
        }
    }
    if !converged && stop.is_none() {
        stop = Some(StopReason::IterationLimit);
    }
    let pr = PageRank {
        scores: view.nodes.iter().cloned().zip(rank).collect(),
        iterations,
        converged,
    };
    Ok(AlgorithmResult::new(view, edges, pr).stopped(stop))
}

// ---- communities -----------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CommunityMethod {
    LabelPropagation,
    Louvain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommunityParams {
    pub method: CommunityMethod,
    /// Visiting order is shuffled from this seed; same seed, same result.
    pub seed: u64,
}

impl Default for CommunityParams {
    fn default() -> Self {
        Self {
            method: CommunityMethod::Louvain,
            seed: 7,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Communities {
    /// Groups, largest first.
    pub groups: Vec<Vec<String>>,
    /// Newman modularity of the grouping on the undirected graph.
    pub modularity: f64,
}

/// Small deterministic xorshift (no external RNG; wasm-safe).
#[derive(Debug, Clone)]
pub(crate) struct XorShift(u64);

impl XorShift {
    pub(crate) fn new(seed: u64) -> Self {
        // splitmix64 scrambles small seeds so 0, 1, 2 differ visibly.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        Self(if z == 0 { 0x2545_F491_4F6C_DD1D } else { z })
    }

    pub(crate) fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    /// Uniform in [0, 1).
    pub(crate) fn next_f32(&mut self) -> f32 {
        (self.next_u64() >> 40) as f32 / (1u64 << 24) as f32
    }

    pub(crate) fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }

    pub(crate) fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            let j = self.below(i + 1);
            v.swap(i, j);
        }
    }
}

/// Undirected weighted adjacency (parallel edges summed, self-loops kept).
fn undirected_weights(view: &GraphView<'_>, opts: &TraversalOptions) -> Vec<Vec<(usize, f64)>> {
    let mut maps: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); view.node_count()];
    for e in view.edges.iter().filter(|e| opts.allows(&e.type_id)) {
        *maps[e.source].entry(e.target).or_default() += 1.0;
        if e.source != e.target {
            *maps[e.target].entry(e.source).or_default() += 1.0;
        }
    }
    maps.into_iter().map(|m| m.into_iter().collect()).collect()
}

/// Community detection on the undirected graph (direction is ignored; the
/// edge-type filter applies).
pub fn communities(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    params: &CommunityParams,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Communities>, AlgorithmError> {
    limits.check_size(view)?;
    let adj = undirected_weights(view, opts);
    let mut rng = XorShift::new(params.seed);
    let (labels, stop) = match params.method {
        CommunityMethod::LabelPropagation => label_propagation(&adj, &mut rng, limits),
        CommunityMethod::Louvain => louvain(&adj, &mut rng, limits),
    };
    let modularity = modularity(&adj, &labels);
    let groups = Components::from_labels(view, &labels).groups;
    Ok(AlgorithmResult::new(
        view,
        view.filtered_edge_count(opts),
        Communities { groups, modularity },
    )
    .stopped(stop))
}

fn label_propagation(
    adj: &[Vec<(usize, f64)>],
    rng: &mut XorShift,
    limits: &AlgorithmLimits,
) -> (Vec<usize>, Option<StopReason>) {
    let n = adj.len();
    let mut labels: Vec<usize> = (0..n).collect();
    let mut order: Vec<usize> = (0..n).collect();
    for _ in 0..limits.max_iterations {
        if limits.cancelled() {
            return (labels, Some(StopReason::Cancelled));
        }
        rng.shuffle(&mut order);
        let mut changed = false;
        for &u in &order {
            let mut votes: BTreeMap<usize, f64> = BTreeMap::new();
            for &(v, w) in &adj[u] {
                if v != u {
                    *votes.entry(labels[v]).or_default() += w;
                }
            }
            // Highest vote; ties prefer the current label, then the lowest.
            let best = votes
                .iter()
                .max_by(|a, b| {
                    a.1.total_cmp(b.1)
                        .then_with(|| (*a.0 == labels[u]).cmp(&(*b.0 == labels[u])))
                        .then_with(|| b.0.cmp(a.0))
                })
                .map(|(l, _)| *l);
            if let Some(l) = best
                && l != labels[u]
            {
                labels[u] = l;
                changed = true;
            }
        }
        if !changed {
            return (labels, None);
        }
    }
    (labels, Some(StopReason::IterationLimit))
}

/// Louvain: local moving, then aggregate communities into super-nodes, until
/// no level improves modularity.
fn louvain(
    adj: &[Vec<(usize, f64)>],
    rng: &mut XorShift,
    limits: &AlgorithmLimits,
) -> (Vec<usize>, Option<StopReason>) {
    let n = adj.len();
    let mut membership: Vec<usize> = (0..n).collect();
    let mut graph: Vec<Vec<(usize, f64)>> = adj.to_vec();
    let mut iterations = 0u32;
    loop {
        let m = graph.len();
        let degree: Vec<f64> = graph
            .iter()
            .enumerate()
            .map(|(i, ns)| {
                ns.iter()
                    .map(|&(j, w)| if j == i { 2.0 * w } else { w })
                    .sum()
            })
            .collect();
        let m2: f64 = degree.iter().sum();
        if m2 == 0.0 {
            break;
        }
        let mut comm: Vec<usize> = (0..m).collect();
        let mut tot = degree.clone();
        let mut order: Vec<usize> = (0..m).collect();
        rng.shuffle(&mut order);
        let mut improved = false;
        loop {
            iterations += 1;
            if iterations > limits.max_iterations {
                return (membership, Some(StopReason::IterationLimit));
            }
            if limits.cancelled() {
                return (membership, Some(StopReason::Cancelled));
            }
            let mut moved = false;
            for &u in &order {
                let cu = comm[u];
                let mut links: BTreeMap<usize, f64> = BTreeMap::new();
                for &(v, w) in &graph[u] {
                    if v != u {
                        *links.entry(comm[v]).or_default() += w;
                    }
                }
                tot[cu] -= degree[u];
                let gain = |c: usize, k_in: f64| k_in - tot[c] * degree[u] / m2;
                let mut best = cu;
                let mut best_gain = gain(cu, links.get(&cu).copied().unwrap_or(0.0));
                for (&c, &k_in) in &links {
                    let g = gain(c, k_in);
                    if g > best_gain + 1e-12 {
                        best = c;
                        best_gain = g;
                    }
                }
                tot[best] += degree[u];
                if best != cu {
                    comm[u] = best;
                    moved = true;
                    improved = true;
                }
            }
            if !moved {
                break;
            }
        }
        if !improved {
            break;
        }
        // Renumber communities densely in first-seen order.
        let mut renum: HashMap<usize, usize> = HashMap::new();
        for c in comm.iter_mut() {
            let next = renum.len();
            *c = *renum.entry(*c).or_insert(next);
        }
        for x in membership.iter_mut() {
            *x = comm[*x];
        }
        let k = renum.len();
        let mut agg: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); k];
        for (u, ns) in graph.iter().enumerate() {
            for &(v, w) in ns {
                // Each undirected link is listed from both ends; a self-loop
                // only once. Keep that convention in the aggregate.
                if u <= v {
                    let (a, b) = (comm[u], comm[v]);
                    *agg[a].entry(b).or_default() += w;
                    if a != b {
                        *agg[b].entry(a).or_default() += w;
                    }
                }
            }
        }
        graph = agg.into_iter().map(|m| m.into_iter().collect()).collect();
        if k == m {
            break;
        }
    }
    (membership, None)
}

/// Newman modularity on an undirected adjacency in the
/// "listed from both ends, self-loop once" convention.
fn modularity(adj: &[Vec<(usize, f64)>], labels: &[usize]) -> f64 {
    let degree: Vec<f64> = adj
        .iter()
        .enumerate()
        .map(|(i, ns)| {
            ns.iter()
                .map(|&(j, w)| if j == i { 2.0 * w } else { w })
                .sum()
        })
        .collect();
    let m2: f64 = degree.iter().sum();
    if m2 == 0.0 {
        return 0.0;
    }
    let mut inside: HashMap<usize, f64> = HashMap::new();
    let mut tot: HashMap<usize, f64> = HashMap::new();
    for (u, ns) in adj.iter().enumerate() {
        *tot.entry(labels[u]).or_default() += degree[u];
        for &(v, w) in ns {
            if labels[u] == labels[v] {
                *inside.entry(labels[u]).or_default() += if u == v { 2.0 * w } else { w };
            }
        }
    }
    tot.iter()
        .map(|(c, t)| inside.get(c).copied().unwrap_or(0.0) / m2 - (t / m2).powi(2))
        .sum()
}

// ---- cycles ----------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Cycles {
    /// Exact: whether the analysed graph has any cycle.
    pub has_cycle: bool,
    /// Up to `max_examples` example cycles (one per cyclic component first).
    pub examples: Vec<Path>,
    /// Nodes that lie on some cycle (directed: in a cyclic SCC).
    pub nodes_on_cycles: usize,
}

/// Cycle detection for dependency and hierarchy checks. Directed options
/// find directed cycles (via SCCs); `Direction::Both` finds undirected
/// cycles (two parallel edges count as a cycle). Examples are bounded by
/// `max_examples`; `stopped_early` says when more exist.
pub fn find_cycles(
    view: &GraphView<'_>,
    opts: &TraversalOptions,
    max_examples: usize,
    limits: &AlgorithmLimits,
) -> Result<AlgorithmResult<Cycles>, AlgorithmError> {
    limits.check_size(view)?;
    let adj = view.adjacency(opts);
    let edges = view.filtered_edge_count(opts);
    let (cycles, stop) = if opts.direction == Direction::Both {
        undirected_cycles(view, &adj, max_examples, limits)
    } else {
        directed_cycles(view, &adj, max_examples, limits)
    };
    Ok(AlgorithmResult::new(view, edges, cycles).stopped(stop))
}

fn directed_cycles(
    view: &GraphView<'_>,
    adj: &[Vec<(usize, usize)>],
    max_examples: usize,
    limits: &AlgorithmLimits,
) -> (Cycles, Option<StopReason>) {
    let labels = tarjan(adj);
    let mut members: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (i, &l) in labels.iter().enumerate() {
        members.entry(l).or_default().push(i);
    }
    let mut cyclic: Vec<Vec<usize>> = members
        .into_values()
        .filter(|g| g.len() > 1 || adj[g[0]].iter().any(|&(v, _)| v == g[0]))
        .collect();
    cyclic.sort_by_key(|g| g[0]);
    let nodes_on_cycles = cyclic.iter().map(Vec::len).sum();
    let mut examples = Vec::new();
    let mut stop = None;
    for group in &cyclic {
        if examples.len() >= max_examples {
            stop = Some(StopReason::CycleLimit);
            break;
        }
        if limits.cancelled() {
            stop = Some(StopReason::Cancelled);
            break;
        }
        let s = group[0];
        if let Some(&(_, e)) = adj[s].iter().find(|&&(v, _)| v == s) {
            examples.push(Path {
                nodes: vec![view.nodes[s].clone()],
                edges: vec![view.edges[e].id.clone()],
                cost: 1.0,
            });
            continue;
        }
        // BFS inside the component from s until an edge leads back to s:
        // the shortest cycle through s.
        let label = labels[s];
        let mut prev: Vec<Option<(usize, usize)>> = vec![None; view.node_count()];
        let mut seen = vec![false; view.node_count()];
        seen[s] = true;
        let mut queue = VecDeque::from([s]);
        'bfs: while let Some(u) = queue.pop_front() {
            for &(v, e) in &adj[u] {
                if labels[v] != label {
                    continue;
                }
                if v == s {
                    let mut p = build_path(view, &prev, s, u, 0.0);
                    p.edges.push(view.edges[e].id.clone());
                    p.cost = p.edges.len() as f64;
                    examples.push(p);
                    break 'bfs;
                }
                if !seen[v] {
                    seen[v] = true;
                    prev[v] = Some((u, e));
                    queue.push_back(v);
                }
            }
        }
    }
    let cycles = Cycles {
        has_cycle: !cyclic.is_empty(),
        examples,
        nodes_on_cycles,
    };
    (cycles, stop)
}

fn undirected_cycles(
    view: &GraphView<'_>,
    adj: &[Vec<(usize, usize)>],
    max_examples: usize,
    limits: &AlgorithmLimits,
) -> (Cycles, Option<StopReason>) {
    // Spanning forest by BFS; every non-tree edge closes one cycle.
    let n = view.node_count();
    let mut parent: Vec<Option<(usize, usize)>> = vec![None; n];
    let mut depth = vec![0usize; n];
    let mut seen = vec![false; n];
    let mut tree_edge = vec![false; view.edge_count()];
    for root in 0..n {
        if seen[root] {
            continue;
        }
        seen[root] = true;
        let mut queue = VecDeque::from([root]);
        while let Some(u) = queue.pop_front() {
            for &(v, e) in &adj[u] {
                if !seen[v] {
                    seen[v] = true;
                    parent[v] = Some((u, e));
                    depth[v] = depth[u] + 1;
                    tree_edge[e] = true;
                    queue.push_back(v);
                }
            }
        }
    }
    let mut on_cycle = vec![false; n];
    let mut examples = Vec::new();
    let mut has_cycle = false;
    let mut stop = None;
    let mut done_edges = vec![false; view.edge_count()];
    for (u, neighbours) in adj.iter().enumerate() {
        for &(v, e) in neighbours {
            if tree_edge[e] || done_edges[e] {
                continue;
            }
            done_edges[e] = true;
            has_cycle = true;
            if limits.cancelled() {
                stop = Some(StopReason::Cancelled);
                break;
            }
            // Walk both ends up to their lowest common ancestor.
            let climb = |mut x: usize, stop_at: usize| {
                let mut nodes = vec![x];
                let mut edges = Vec::new();
                while x != stop_at {
                    let (p, pe) = parent[x].expect("non-root has a parent");
                    edges.push(pe);
                    nodes.push(p);
                    x = p;
                }
                (nodes, edges)
            };
            let lca = {
                let (mut a, mut b) = (u, v);
                while a != b {
                    if depth[a] >= depth[b] {
                        a = parent[a].expect("non-root has a parent").0;
                    } else {
                        b = parent[b].expect("non-root has a parent").0;
                    }
                }
                a
            };
            let (left_nodes, left_edges) = climb(u, lca);
            let (right_nodes, right_edges) = climb(v, lca);
            for &x in left_nodes.iter().chain(&right_nodes) {
                on_cycle[x] = true;
            }
            if examples.len() >= max_examples {
                stop.get_or_insert(StopReason::CycleLimit);
                continue;
            }
            // lca … u, the closing edge, then v … up to (not including) lca.
            let mut nodes: Vec<usize> = left_nodes.iter().rev().copied().collect();
            nodes.extend(&right_nodes[..right_nodes.len() - 1]);
            let mut edge_ids: Vec<usize> = left_edges.iter().rev().copied().collect();
            edge_ids.push(e);
            edge_ids.extend(&right_edges);
            examples.push(Path {
                cost: edge_ids.len() as f64,
                nodes: nodes.iter().map(|&i| view.nodes[i].clone()).collect(),
                edges: edge_ids.iter().map(|&i| view.edges[i].id.clone()).collect(),
            });
        }
        if stop == Some(StopReason::Cancelled) {
            break;
        }
    }
    let cycles = Cycles {
        has_cycle,
        examples,
        nodes_on_cycles: on_cycle.iter().filter(|x| **x).count(),
    };
    (cycles, stop)
}

#[cfg(test)]
#[path = "algorithms_tests.rs"]
mod tests;
