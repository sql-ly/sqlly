//! Layouts (spec §12, §14): deterministic force-directed (Barnes-Hut for
//! large scenes, incremental, pinned nodes fixed, seeded by
//! `SQLLY_GRAPH_LAYOUT_SEED`), hierarchical, radial, circular. Pure; the
//! app runs it off the UI thread. Owned by slice S3.
//!
//! - Force: Fruchterman-Reingold with cooling, overlap repulsion by radius,
//!   weak gravity so disconnected parts stay together, and a Barnes-Hut
//!   quadtree above [`BARNES_HUT_THRESHOLD`] nodes. [`ForceSim`] runs it in
//!   slices so the app can animate and cancel. Existing positions are the
//!   starting point (and move less), so an expansion never resets the
//!   graph; new nodes start next to their placed neighbours.
//! - Hierarchical: Sugiyama-lite (cycle breaking, longest-path layers,
//!   barycentre crossing reduction).
//! - Radial: BFS rings from the roots, angular wedges by subtree size.
//! - Circular and grid.
//!
//! Every layout keeps pinned nodes where they are and never returns NaN.

use super::algorithms::XorShift;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::f32::consts::TAU;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayoutKind {
    Force,
    Hierarchical,
    Radial,
    Circular,
    Grid,
}

/// One node handed to a layout. `position` is the current position (kept
/// for stability, spec §4: the graph is never reset on expansion); pinned
/// nodes never move.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutNode {
    pub id: String,
    pub position: Option<(f32, f32)>,
    pub pinned: bool,
    /// Radius in world units (hit area / overlap avoidance).
    pub radius: f32,
}

/// An edge between `nodes[source]` and `nodes[target]`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutEdge {
    pub source: usize,
    pub target: usize,
    pub weight: f32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutParams {
    pub kind: LayoutKind,
    /// Deterministic seed (`SQLLY_GRAPH_LAYOUT_SEED` in demos and tests).
    pub seed: u64,
    /// Upper bound on simulation steps for one call.
    pub max_iterations: u32,
    /// Root node indexes for hierarchical/radial layouts.
    pub roots: Vec<usize>,
}

impl Default for LayoutParams {
    fn default() -> Self {
        Self {
            kind: LayoutKind::Force,
            seed: 7,
            max_iterations: 300,
            roots: Vec::new(),
        }
    }
}

/// Above this many nodes the force layout approximates repulsion with a
/// Barnes-Hut quadtree.
pub const BARNES_HUT_THRESHOLD: usize = 500;
/// Barnes-Hut opening angle.
const THETA: f32 = 0.8;
/// Gap kept between node rims.
const PADDING: f32 = 8.0;
/// Extra spacing per radial, circular and grid slot for node captions.
const RADIAL_LABEL_ROOM: f32 = 80.0;
/// Extra natural edge length in the force layout for node captions.
const FORCE_LABEL_ROOM: f32 = 60.0;
const DEFAULT_RADIUS: f32 = 12.0;
const COOLING: f32 = 0.95;
const GRAVITY: f32 = 0.08;
/// Nodes that already had a position move this much slower than new ones.
const SETTLED_MOBILITY: f32 = 0.25;

/// Positions for every node, in `nodes` order.
pub fn layout(
    nodes: &[LayoutNode],
    edges: &[LayoutEdge],
    params: &LayoutParams,
) -> Vec<(f32, f32)> {
    let input = Input::new(nodes, edges);
    let mut out = match params.kind {
        LayoutKind::Force => {
            let mut sim = ForceSim::new(nodes, edges, params);
            sim.step(params.max_iterations);
            return sim.pos;
        }
        LayoutKind::Hierarchical => hierarchical(&input, params),
        LayoutKind::Radial => radial(&input, params),
        LayoutKind::Circular => circular(&input),
        LayoutKind::Grid => grid(&input),
    };
    for (i, p) in out.iter_mut().enumerate() {
        if input.pinned[i]
            && let Some(at) = input.position[i]
        {
            *p = at;
        }
    }
    let fixed: Vec<bool> = (0..out.len())
        .map(|i| input.pinned[i] && input.position[i].is_some())
        .collect();
    resolve_overlaps(&mut out, &input.radius, &fixed, 4);
    out
}

/// Sanitised input: finite radii and positions, in-range edges.
struct Input {
    n: usize,
    position: Vec<Option<(f32, f32)>>,
    pinned: Vec<bool>,
    radius: Vec<f32>,
    /// (source, target, weight), self-loops kept (layouts skip them).
    edges: Vec<(usize, usize, f32)>,
}

impl Input {
    fn new(nodes: &[LayoutNode], edges: &[LayoutEdge]) -> Self {
        let n = nodes.len();
        let finite = |p: (f32, f32)| p.0.is_finite() && p.1.is_finite();
        Self {
            n,
            position: nodes
                .iter()
                .map(|x| x.position.filter(|p| finite(*p)))
                .collect(),
            pinned: nodes.iter().map(|x| x.pinned).collect(),
            radius: nodes
                .iter()
                .map(|x| {
                    if x.radius.is_finite() && x.radius > 0.0 {
                        x.radius
                    } else {
                        DEFAULT_RADIUS
                    }
                })
                .collect(),
            edges: edges
                .iter()
                .filter(|e| e.source < n && e.target < n)
                .map(|e| {
                    let w = if e.weight.is_finite() && e.weight > 0.0 {
                        e.weight.clamp(0.1, 10.0)
                    } else {
                        1.0
                    };
                    (e.source, e.target, w)
                })
                .collect(),
        }
    }

    fn max_radius(&self) -> f32 {
        self.radius.iter().copied().fold(DEFAULT_RADIUS, f32::max)
    }

    fn undirected(&self) -> Vec<Vec<usize>> {
        let mut adj = vec![Vec::new(); self.n];
        for &(s, t, _) in &self.edges {
            if s != t {
                adj[s].push(t);
                adj[t].push(s);
            }
        }
        for a in &mut adj {
            a.sort_unstable();
            a.dedup();
        }
        adj
    }
}

/// Unit vector for two coincident points, from their indexes (so it is
/// deterministic and differs per pair).
fn split_direction(i: usize, j: usize) -> (f32, f32) {
    let a = ((i.wrapping_mul(7919) ^ j.wrapping_mul(104_729)) % 360) as f32 / 360.0 * TAU;
    (a.cos(), a.sin())
}

/// Push overlapping nodes apart (rims at least [`PADDING`] apart) with a
/// spatial hash; fixed nodes do not move. A few passes are enough for the
/// small residual overlaps layouts leave.
pub fn resolve_overlaps(pos: &mut [(f32, f32)], radius: &[f32], fixed: &[bool], passes: u32) {
    let n = pos.len();
    if n < 2 {
        return;
    }
    let max_r = radius.iter().copied().fold(DEFAULT_RADIUS, f32::max);
    let cell = 2.0 * max_r + PADDING;
    for _ in 0..passes {
        let mut grid: HashMap<(i64, i64), Vec<usize>> = HashMap::new();
        for (i, p) in pos.iter().enumerate() {
            let key = ((p.0 / cell).floor() as i64, (p.1 / cell).floor() as i64);
            grid.entry(key).or_default().push(i);
        }
        let mut moved = false;
        for i in 0..n {
            let (cx, cy) = (
                (pos[i].0 / cell).floor() as i64,
                (pos[i].1 / cell).floor() as i64,
            );
            for dx in -1..=1 {
                for dy in -1..=1 {
                    let Some(bucket) = grid.get(&(cx + dx, cy + dy)) else {
                        continue;
                    };
                    for &j in bucket {
                        if j <= i || (fixed[i] && fixed[j]) {
                            continue;
                        }
                        let min = radius[i] + radius[j] + PADDING;
                        let (mut ux, mut uy) = (pos[j].0 - pos[i].0, pos[j].1 - pos[i].1);
                        let d = (ux * ux + uy * uy).sqrt();
                        if d >= min {
                            continue;
                        }
                        if d < 1e-3 {
                            (ux, uy) = split_direction(i, j);
                        } else {
                            ux /= d;
                            uy /= d;
                        }
                        let push = min - d;
                        let (wi, wj) = match (fixed[i], fixed[j]) {
                            (true, _) => (0.0, 1.0),
                            (_, true) => (1.0, 0.0),
                            _ => (0.5, 0.5),
                        };
                        pos[i].0 -= ux * push * wi;
                        pos[i].1 -= uy * push * wi;
                        pos[j].0 += ux * push * wj;
                        pos[j].1 += uy * push * wj;
                        moved = true;
                    }
                }
            }
        }
        if !moved {
            break;
        }
    }
}

// ---- force -----------------------------------------------------------------

/// An incremental force-directed simulation. Call [`ForceSim::step`] from a
/// background task as often as the app wants frames; stop calling it to
/// cancel. Same inputs and seed, same positions.
#[derive(Debug, Clone)]
pub struct ForceSim {
    pos: Vec<(f32, f32)>,
    fixed: Vec<bool>,
    mobility: Vec<f32>,
    radius: Vec<f32>,
    edges: Vec<(usize, usize, f32)>,
    /// Ideal edge length.
    k: f32,
    temperature: f32,
    iterations: u32,
    converged: bool,
}

impl ForceSim {
    pub fn new(nodes: &[LayoutNode], edges: &[LayoutEdge], params: &LayoutParams) -> Self {
        let input = Input::new(nodes, edges);
        let n = input.n;
        let avg_r = if n == 0 {
            DEFAULT_RADIUS
        } else {
            input.radius.iter().sum::<f32>() / n as f32
        };
        // Natural edge length: the two circles, a gap, and room for the
        // captions under them, which run wider than the circles.
        let k = (2.0 * avg_r + 40.0 + FORCE_LABEL_ROOM).max(30.0);
        let preplaced = input.position.iter().filter(|p| p.is_some()).count();
        let pos = initial_positions(&input, k, params.seed);
        let mobility = input
            .position
            .iter()
            .map(|p| if p.is_some() { SETTLED_MOBILITY } else { 1.0 })
            .collect();
        let temperature = if preplaced > 0 {
            k
        } else {
            (k * (n as f32).sqrt() / 10.0).max(k)
        };
        Self {
            fixed: input.pinned.clone(),
            pos,
            mobility,
            radius: input.radius,
            edges: input.edges.into_iter().filter(|(s, t, _)| s != t).collect(),
            k,
            temperature,
            iterations: 0,
            converged: n <= 1,
        }
    }

    /// Run up to `n` iterations; returns whether the layout has converged.
    pub fn step(&mut self, n: u32) -> bool {
        for _ in 0..n {
            if self.converged {
                break;
            }
            self.iterate();
        }
        resolve_overlaps(&mut self.pos, &self.radius, &self.fixed, 2);
        self.converged
    }

    pub fn positions(&self) -> &[(f32, f32)] {
        &self.pos
    }

    pub fn converged(&self) -> bool {
        self.converged
    }

    pub fn iterations(&self) -> u32 {
        self.iterations
    }

    /// Move a node (a drag) and optionally fix it there. The simulation
    /// warms up again so neighbours follow.
    pub fn set_position(&mut self, index: usize, at: (f32, f32), fixed: bool) {
        if index < self.pos.len() && at.0.is_finite() && at.1.is_finite() {
            self.pos[index] = at;
            self.fixed[index] = fixed;
            self.temperature = self.temperature.max(self.k * 0.5);
            self.converged = false;
        }
    }

    fn iterate(&mut self) {
        let n = self.pos.len();
        let k2 = self.k * self.k;
        let mut disp = vec![(0.0f32, 0.0f32); n];
        if n > BARNES_HUT_THRESHOLD {
            let tree = QuadTree::build(&self.pos);
            for (i, d) in disp.iter_mut().enumerate() {
                *d = tree.repulsion(i, &self.pos, &self.radius, k2);
            }
        } else {
            for i in 0..n {
                for j in (i + 1)..n {
                    let (fx, fy) = repulse(i, j, &self.pos, &self.radius, k2);
                    disp[i].0 += fx;
                    disp[i].1 += fy;
                    disp[j].0 -= fx;
                    disp[j].1 -= fy;
                }
            }
        }
        for &(s, t, w) in &self.edges {
            let (dx, dy) = (self.pos[s].0 - self.pos[t].0, self.pos[s].1 - self.pos[t].1);
            let d = (dx * dx + dy * dy).sqrt();
            if d < 1e-3 {
                continue;
            }
            let f = d / self.k * w;
            let (fx, fy) = (dx * f, dy * f);
            disp[s].0 -= fx;
            disp[s].1 -= fy;
            disp[t].0 += fx;
            disp[t].1 += fy;
        }
        let (cx, cy) = centroid(&self.pos);
        let mut max_step = 0.0f32;
        for (i, d) in disp.iter_mut().enumerate() {
            if self.fixed[i] {
                continue;
            }
            let (gx, gy) = (self.pos[i].0 - cx, self.pos[i].1 - cy);
            let gd = (gx * gx + gy * gy).sqrt();
            if gd > 1e-3 {
                d.0 -= gx / gd * GRAVITY * self.k;
                d.1 -= gy / gd * GRAVITY * self.k;
            }
            let (dx, dy) = *d;
            let len = (dx * dx + dy * dy).sqrt();
            if !len.is_finite() || len < 1e-6 {
                continue;
            }
            let step = len.min(self.temperature) * self.mobility[i];
            let next = (
                self.pos[i].0 + dx / len * step,
                self.pos[i].1 + dy / len * step,
            );
            if next.0.is_finite() && next.1.is_finite() {
                self.pos[i] = next;
                max_step = max_step.max(step);
            }
        }
        self.iterations += 1;
        self.temperature *= COOLING;
        if max_step < self.k * 0.01 || self.temperature < self.k * 0.005 {
            self.converged = true;
        }
    }
}

fn centroid(pos: &[(f32, f32)]) -> (f32, f32) {
    if pos.is_empty() {
        return (0.0, 0.0);
    }
    let n = pos.len() as f32;
    let (sx, sy) = pos
        .iter()
        .fold((0.0, 0.0), |(ax, ay), p| (ax + p.0, ay + p.1));
    (sx / n, sy / n)
}

/// Repulsive force on `i` from `j` (Fruchterman-Reingold `k²/d`, plus a
/// strong push while their rims overlap).
fn repulse(i: usize, j: usize, pos: &[(f32, f32)], radius: &[f32], k2: f32) -> (f32, f32) {
    let (mut dx, mut dy) = (pos[i].0 - pos[j].0, pos[i].1 - pos[j].1);
    let mut d = (dx * dx + dy * dy).sqrt();
    if d < 1e-3 {
        (dx, dy) = split_direction(i, j);
        d = 1e-3;
    } else {
        dx /= d;
        dy /= d;
    }
    let mut f = k2 / d;
    let min = radius[i] + radius[j] + PADDING;
    if d < min {
        f += (min - d) * 4.0 * k2.sqrt() / min;
    }
    (dx * f, dy * f)
}

/// Barnes-Hut quadtree over node positions (arena allocated).
struct QuadTree {
    quads: Vec<Quad>,
}

struct Quad {
    cx: f32,
    cy: f32,
    half: f32,
    mass: f32,
    sx: f32,
    sy: f32,
    /// Child quad indexes (0 = none; the root is never a child).
    children: [usize; 4],
    /// Bodies held by a leaf (more than one only at the depth limit).
    bodies: Vec<usize>,
}

const MAX_DEPTH: u32 = 24;

impl QuadTree {
    fn build(pos: &[(f32, f32)]) -> Self {
        let (mut minx, mut miny, mut maxx, mut maxy) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for p in pos {
            minx = minx.min(p.0);
            miny = miny.min(p.1);
            maxx = maxx.max(p.0);
            maxy = maxy.max(p.1);
        }
        let half = ((maxx - minx).max(maxy - miny) / 2.0).max(1.0) + 1.0;
        let mut tree = Self {
            quads: vec![Quad::new((minx + maxx) / 2.0, (miny + maxy) / 2.0, half)],
        };
        for i in 0..pos.len() {
            tree.insert(0, i, pos, 0);
        }
        tree
    }

    fn insert(&mut self, q: usize, body: usize, pos: &[(f32, f32)], depth: u32) {
        let p = pos[body];
        {
            let quad = &mut self.quads[q];
            quad.mass += 1.0;
            quad.sx += p.0;
            quad.sy += p.1;
        }
        let is_leaf = self.quads[q].children == [0; 4];
        if is_leaf {
            if self.quads[q].bodies.is_empty() || depth >= MAX_DEPTH {
                self.quads[q].bodies.push(body);
                return;
            }
            // Split: move the existing bodies down one level.
            let existing = std::mem::take(&mut self.quads[q].bodies);
            for c in 0..4 {
                let (cx, cy, h) = {
                    let quad = &self.quads[q];
                    let h = quad.half / 2.0;
                    let ox = if c & 1 == 0 { -h } else { h };
                    let oy = if c & 2 == 0 { -h } else { h };
                    (quad.cx + ox, quad.cy + oy, h)
                };
                self.quads.push(Quad::new(cx, cy, h));
                let idx = self.quads.len() - 1;
                self.quads[q].children[c] = idx;
            }
            for b in existing {
                let c = self.child_for(q, pos[b]);
                self.insert(c, b, pos, depth + 1);
            }
        }
        let c = self.child_for(q, p);
        self.insert(c, body, pos, depth + 1);
    }

    fn child_for(&self, q: usize, p: (f32, f32)) -> usize {
        let quad = &self.quads[q];
        let c = usize::from(p.0 >= quad.cx) | (usize::from(p.1 >= quad.cy) << 1);
        quad.children[c]
    }

    fn repulsion(&self, i: usize, pos: &[(f32, f32)], radius: &[f32], k2: f32) -> (f32, f32) {
        let (mut fx, mut fy) = (0.0, 0.0);
        let mut stack = vec![0usize];
        while let Some(q) = stack.pop() {
            let quad = &self.quads[q];
            if quad.mass == 0.0 {
                continue;
            }
            if quad.children == [0; 4] {
                for &j in &quad.bodies {
                    if j != i {
                        let (x, y) = repulse(i, j, pos, radius, k2);
                        fx += x;
                        fy += y;
                    }
                }
                continue;
            }
            let (mx, my) = (quad.sx / quad.mass, quad.sy / quad.mass);
            let (dx, dy) = (pos[i].0 - mx, pos[i].1 - my);
            let d = (dx * dx + dy * dy).sqrt();
            if d > 1e-3 && (2.0 * quad.half) / d < THETA {
                let f = k2 * quad.mass / d;
                fx += dx / d * f;
                fy += dy / d * f;
            } else {
                stack.extend(quad.children.iter().copied().filter(|&c| c != 0));
            }
        }
        (fx, fy)
    }
}

impl Quad {
    fn new(cx: f32, cy: f32, half: f32) -> Self {
        Self {
            cx,
            cy,
            half,
            mass: 0.0,
            sx: 0.0,
            sy: 0.0,
            children: [0; 4],
            bodies: Vec::new(),
        }
    }
}

/// Keep known positions; put each new node next to its already-placed
/// neighbours (so an expansion grows out of the node it came from); seed
/// the rest in a disc from the seed.
fn initial_positions(input: &Input, k: f32, seed: u64) -> Vec<(f32, f32)> {
    let n = input.n;
    let adj = input.undirected();
    let mut rng = XorShift::new(seed);
    let mut pos: Vec<(f32, f32)> = input
        .position
        .iter()
        .map(|p| p.unwrap_or((0.0, 0.0)))
        .collect();
    let mut placed: Vec<bool> = input.position.iter().map(Option::is_some).collect();
    let disc = k * (n as f32).sqrt() * 0.5;
    loop {
        let mut progress = true;
        while progress {
            progress = false;
            for i in 0..n {
                if placed[i] {
                    continue;
                }
                let around: Vec<(f32, f32)> = adj[i]
                    .iter()
                    .filter(|&&j| placed[j])
                    .map(|&j| pos[j])
                    .collect();
                if around.is_empty() {
                    continue;
                }
                let (cx, cy) = centroid(&around);
                let a = rng.next_f32() * TAU;
                let r = k * (0.5 + 0.5 * rng.next_f32());
                pos[i] = (cx + r * a.cos(), cy + r * a.sin());
                placed[i] = true;
                progress = true;
            }
        }
        let Some(i) = (0..n).find(|&i| !placed[i]) else {
            break;
        };
        let placed_pos: Vec<(f32, f32)> = (0..n).filter(|&j| placed[j]).map(|j| pos[j]).collect();
        let (cx, cy) = centroid(&placed_pos);
        let a = rng.next_f32() * TAU;
        let r = disc * rng.next_f32().sqrt();
        pos[i] = (cx + r * a.cos(), cy + r * a.sin());
        placed[i] = true;
    }
    pos
}

// ---- hierarchical ------------------------------------------------------------

fn hierarchical(input: &Input, params: &LayoutParams) -> Vec<(f32, f32)> {
    let n = input.n;
    if n == 0 {
        return Vec::new();
    }
    let is_root: Vec<bool> = (0..n).map(|i| params.roots.contains(&i)).collect();
    // Directed edges, self-loops dropped, edges into a root turned around so
    // roots end up on top.
    let mut dag: Vec<(usize, usize)> = input
        .edges
        .iter()
        .filter(|(s, t, _)| s != t)
        .map(|&(s, t, _)| {
            if is_root[t] && !is_root[s] {
                (t, s)
            } else {
                (s, t)
            }
        })
        .collect();
    dag.sort_unstable();
    dag.dedup();
    let mut out_adj = vec![Vec::new(); n];
    for &(s, t) in &dag {
        out_adj[s].push(t);
    }
    // Cycle breaking: iterative DFS; an edge to a node still on the stack is
    // a back edge and gets reversed.
    let mut indeg = vec![0usize; n];
    for &(_, t) in &dag {
        indeg[t] += 1;
    }
    let mut order: Vec<usize> = (0..n).filter(|&i| is_root[i]).collect();
    order.extend((0..n).filter(|&i| !is_root[i] && indeg[i] == 0));
    order.extend((0..n).filter(|&i| !is_root[i] && indeg[i] != 0));
    let mut state = vec![0u8; n]; // 0 new, 1 on stack, 2 done
    let mut reversed: HashSet<(usize, usize)> = HashSet::new();
    for &start in &order {
        if state[start] != 0 {
            continue;
        }
        let mut frames = vec![(start, 0usize)];
        state[start] = 1;
        while let Some((v, pos)) = frames.last_mut() {
            let v = *v;
            if let Some(&w) = out_adj[v].get(*pos) {
                *pos += 1;
                match state[w] {
                    0 => {
                        state[w] = 1;
                        frames.push((w, 0));
                    }
                    1 => {
                        reversed.insert((v, w));
                    }
                    _ => {}
                }
            } else {
                state[v] = 2;
                frames.pop();
            }
        }
    }
    let mut acyclic: Vec<(usize, usize)> = dag
        .iter()
        .map(|&e| if reversed.contains(&e) { (e.1, e.0) } else { e })
        .collect();
    acyclic.sort_unstable();
    acyclic.dedup();
    // Longest-path layering (Kahn).
    let mut succ = vec![Vec::new(); n];
    let mut pred = vec![Vec::new(); n];
    let mut indeg = vec![0usize; n];
    for &(s, t) in &acyclic {
        succ[s].push(t);
        pred[t].push(s);
        indeg[t] += 1;
    }
    let mut layer = vec![0usize; n];
    let mut queue: VecDeque<usize> = (0..n).filter(|&i| indeg[i] == 0).collect();
    while let Some(u) = queue.pop_front() {
        for &v in &succ[u] {
            layer[v] = layer[v].max(layer[u] + 1);
            indeg[v] -= 1;
            if indeg[v] == 0 {
                queue.push_back(v);
            }
        }
    }
    let depth = layer.iter().copied().max().unwrap_or(0) + 1;
    let mut layers: Vec<Vec<usize>> = vec![Vec::new(); depth];
    for i in 0..n {
        layers[layer[i]].push(i);
    }
    // Barycentre sweeps; keep the ordering with the fewest crossings.
    let mut rank = vec![0f32; n];
    let set_rank = |layers: &[Vec<usize>], rank: &mut [f32]| {
        for l in layers {
            for (p, &v) in l.iter().enumerate() {
                rank[v] = p as f32;
            }
        }
    };
    set_rank(&layers, &mut rank);
    let count = |layers: &[Vec<usize>], rank: &[f32]| crossings(&acyclic, &layer, layers, rank);
    let mut best = layers.clone();
    let mut best_crossings = count(&layers, &rank);
    for sweep in 0..8 {
        let down = sweep % 2 == 0;
        let range: Vec<usize> = if down {
            (1..depth).collect()
        } else {
            (0..depth.saturating_sub(1)).rev().collect()
        };
        for l in range {
            let neighbours = if down { &pred } else { &succ };
            let mut keyed: Vec<(f32, usize)> = layers[l]
                .iter()
                .map(|&v| {
                    let ns = &neighbours[v];
                    let b = if ns.is_empty() {
                        rank[v]
                    } else {
                        ns.iter().map(|&u| rank[u]).sum::<f32>() / ns.len() as f32
                    };
                    (b, v)
                })
                .collect();
            keyed.sort_by(|a, b| a.0.total_cmp(&b.0).then(rank[a.1].total_cmp(&rank[b.1])));
            layers[l] = keyed.into_iter().map(|(_, v)| v).collect();
            for (p, &v) in layers[l].iter().enumerate() {
                rank[v] = p as f32;
            }
        }
        let c = count(&layers, &rank);
        if c < best_crossings {
            best_crossings = c;
            best = layers.clone();
        }
    }
    let max_r = input.max_radius();
    let dx = 2.0 * max_r + 30.0;
    let dy = 2.0 * max_r + 80.0;
    let mut out = vec![(0.0, 0.0); n];
    for (l, nodes) in best.iter().enumerate() {
        let mid = (nodes.len() as f32 - 1.0) / 2.0;
        for (p, &v) in nodes.iter().enumerate() {
            out[v] = ((p as f32 - mid) * dx, l as f32 * dy);
        }
    }
    out
}

/// Crossings between adjacent layers (edges spanning more layers are
/// ignored). Skipped on very large graphs, where it would cost more than
/// the sweeps.
fn crossings(
    edges: &[(usize, usize)],
    layer: &[usize],
    layers: &[Vec<usize>],
    rank: &[f32],
) -> usize {
    if edges.len() > 5_000 {
        return 0;
    }
    let mut by_layer: Vec<Vec<(f32, f32)>> = vec![Vec::new(); layers.len()];
    for &(s, t) in edges {
        if layer[t] == layer[s] + 1 {
            by_layer[layer[s]].push((rank[s], rank[t]));
        }
    }
    by_layer
        .iter()
        .map(|es| {
            let mut c = 0;
            for i in 0..es.len() {
                for j in (i + 1)..es.len() {
                    let (a, b) = (es[i], es[j]);
                    if (a.0 - b.0) * (a.1 - b.1) < 0.0 {
                        c += 1;
                    }
                }
            }
            c
        })
        .sum()
}

// ---- radial ------------------------------------------------------------------

fn components(adj: &[Vec<usize>]) -> Vec<Vec<usize>> {
    let n = adj.len();
    let mut seen = vec![false; n];
    let mut out = Vec::new();
    for s in 0..n {
        if seen[s] {
            continue;
        }
        seen[s] = true;
        let mut comp = vec![s];
        let mut i = 0;
        while i < comp.len() {
            for &v in &adj[comp[i]] {
                if !seen[v] {
                    seen[v] = true;
                    comp.push(v);
                }
            }
            i += 1;
        }
        out.push(comp);
    }
    out
}

fn radial(input: &Input, params: &LayoutParams) -> Vec<(f32, f32)> {
    let n = input.n;
    let adj = input.undirected();
    let max_r = input.max_radius();
    // Room for each node's caption as well as its circle: captions sit
    // under the node and run wider than it, so tight rings overlap them.
    let slot = 2.0 * max_r + PADDING * 2.0 + RADIAL_LABEL_ROOM;
    let gap = 2.0 * max_r + 60.0 + RADIAL_LABEL_ROOM;
    let mut out = vec![(0.0, 0.0); n];
    let mut cursor_x = 0.0f32;
    let mut first = true;
    for comp in components(&adj) {
        let mut sources: Vec<usize> = comp
            .iter()
            .copied()
            .filter(|i| params.roots.contains(i))
            .collect();
        if sources.is_empty() {
            let hub = comp
                .iter()
                .copied()
                .max_by(|&a, &b| adj[a].len().cmp(&adj[b].len()).then(b.cmp(&a)))
                .expect("components are non-empty");
            sources.push(hub);
        }
        sources.sort_unstable();
        // BFS tree from the sources.
        let mut depth = vec![usize::MAX; n];
        let mut parent = vec![usize::MAX; n];
        let mut order = Vec::with_capacity(comp.len());
        for &s in &sources {
            depth[s] = 0;
            order.push(s);
        }
        let mut i = 0;
        while i < order.len() {
            let u = order[i];
            for &v in &adj[u] {
                if depth[v] == usize::MAX {
                    depth[v] = depth[u] + 1;
                    parent[v] = u;
                    order.push(v);
                }
            }
            i += 1;
        }
        // Leaves per subtree decide each wedge's share of the circle.
        let mut leaves = vec![0f32; n];
        let mut children: HashMap<usize, Vec<usize>> = HashMap::new();
        for &v in order.iter().rev() {
            if leaves[v] == 0.0 {
                leaves[v] = 1.0;
            }
            if parent[v] != usize::MAX {
                leaves[parent[v]] += leaves[v];
                children.entry(parent[v]).or_default().push(v);
            }
        }
        for c in children.values_mut() {
            c.reverse();
        }
        // Ring radii: one gap per level, wider when a ring is crowded.
        let max_depth = order.iter().map(|&v| depth[v]).max().unwrap_or(0);
        let mut per_ring = vec![0usize; max_depth + 1];
        for &v in &order {
            per_ring[depth[v]] += 1;
        }
        let mut ring = vec![0f32; max_depth + 1];
        for d in 0..=max_depth {
            let base = if d == 0 {
                if sources.len() > 1 { gap * 0.5 } else { 0.0 }
            } else {
                ring[d - 1] + gap
            };
            let crowded = if per_ring[d] > 1 {
                per_ring[d] as f32 * slot / TAU
            } else {
                0.0
            };
            ring[d] = base.max(crowded);
        }
        let extent = ring[max_depth] + max_r;
        let center_x = if first { 0.0 } else { cursor_x + extent };
        first = false;
        // Assign wedges top-down.
        let total: f32 = sources.iter().map(|&s| leaves[s]).sum();
        let mut wedge: Vec<(f32, f32)> = vec![(0.0, 0.0); n];
        let mut start = 0.0;
        for &s in &sources {
            let w = TAU * leaves[s] / total;
            wedge[s] = (start, start + w);
            start += w;
        }
        for &v in &order {
            let (a0, a1) = wedge[v];
            let mid = (a0 + a1) / 2.0;
            let r = ring[depth[v]];
            out[v] = (center_x + r * mid.cos(), r * mid.sin());
            if let Some(cs) = children.get(&v) {
                let mut s = a0;
                for &c in cs {
                    let w = (a1 - a0) * leaves[c] / leaves[v].max(1.0);
                    wedge[c] = (s, s + w);
                    s += w;
                }
            }
        }
        cursor_x = center_x + extent + gap;
    }
    out
}

// ---- circular / grid -----------------------------------------------------------

fn circular(input: &Input) -> Vec<(f32, f32)> {
    let n = input.n;
    if n <= 1 {
        return vec![(0.0, 0.0); n];
    }
    // Components stay contiguous (BFS order) so most edges are short chords.
    let order: Vec<usize> = components(&input.undirected())
        .into_iter()
        .flatten()
        .collect();
    // Room for captions too, as in the radial layout.
    let slot = 2.0 * input.max_radius() + PADDING * 2.0 + RADIAL_LABEL_ROOM;
    let r = (n as f32 * slot / TAU).max(slot);
    let mut out = vec![(0.0, 0.0); n];
    for (p, &v) in order.iter().enumerate() {
        let a = p as f32 / n as f32 * TAU;
        out[v] = (r * a.cos(), r * a.sin());
    }
    out
}

fn grid(input: &Input) -> Vec<(f32, f32)> {
    let n = input.n;
    let cols = (n as f32).sqrt().ceil().max(1.0) as usize;
    let rows = n.div_ceil(cols);
    let cell = 2.0 * input.max_radius() + PADDING * 3.0 + RADIAL_LABEL_ROOM;
    let (ox, oy) = (
        (cols as f32 - 1.0) * cell / 2.0,
        (rows as f32 - 1.0) * cell / 2.0,
    );
    (0..n)
        .map(|i| ((i % cols) as f32 * cell - ox, (i / cols) as f32 * cell - oy))
        .collect()
}

#[cfg(test)]
#[path = "layout_tests.rs"]
mod tests;
