//! Force-directed layout for the graph result view (features 10, 11).
//!
//! A velocity-Verlet simulation in the style of d3-force: springs along
//! edges, many-body repulsion (Barnes–Hut, so a few thousand nodes stay
//! interactive), and a weak pull toward the origin that keeps disconnected
//! components together. The simulation cools by `alpha` and stops on its
//! own; the view ticks it a few times per frame until it is still.
//!
//! Deterministic: the same graph and seed always give the same positions,
//! so tests and screenshots are stable. Expanding a node ([`ForceLayout::sync`]
//! with an anchor) keeps every existing position, places the new nodes
//! around the anchor and reheats gently, so the picture grows instead of
//! reshuffling.

use super::super::result::GraphResult;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Vec2 {
    pub x: f32,
    pub y: f32,
}

impl Vec2 {
    pub const ZERO: Vec2 = Vec2 { x: 0.0, y: 0.0 };

    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn plus(self, o: Vec2) -> Vec2 {
        Vec2::new(self.x + o.x, self.y + o.y)
    }

    pub fn minus(self, o: Vec2) -> Vec2 {
        Vec2::new(self.x - o.x, self.y - o.y)
    }

    pub fn scale(self, k: f32) -> Vec2 {
        Vec2::new(self.x * k, self.y * k)
    }

    pub fn len(self) -> f32 {
        (self.x * self.x + self.y * self.y).sqrt()
    }

    pub fn dist(self, o: Vec2) -> f32 {
        self.minus(o).len()
    }

    pub fn is_finite(self) -> bool {
        self.x.is_finite() && self.y.is_finite()
    }
}

/// Simulation constants. The defaults suit 10–3,000 nodes at 1:1 zoom.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LayoutParams {
    /// Rest length of an edge spring, in world units (≈ pixels at zoom 1).
    pub link_distance: f32,
    /// Many-body strength; negative repels.
    pub charge: f32,
    /// Pull toward the origin, per tick, scaled by alpha.
    pub gravity: f32,
    /// Fraction of velocity lost per tick.
    pub velocity_decay: f32,
    /// The simulation stops below this temperature.
    pub alpha_min: f32,
    /// Cooling per tick.
    pub alpha_decay: f32,
    /// Barnes–Hut accuracy (smaller is more exact).
    pub theta: f32,
    /// Repulsion is ignored beyond this distance.
    pub max_distance: f32,
}

impl Default for LayoutParams {
    fn default() -> Self {
        let alpha_min = 0.002_f32;
        Self {
            link_distance: 80.0,
            charge: -320.0,
            gravity: 0.045,
            velocity_decay: 0.4,
            alpha_min,
            // Cools from 1 to alpha_min in ~300 ticks, like d3.
            alpha_decay: 1.0 - alpha_min.powf(1.0 / 300.0),
            theta: 0.9,
            max_distance: 1200.0,
        }
    }
}

/// Positions for the nodes of a [`GraphResult`], by node id.
#[derive(Debug, Clone)]
pub struct ForceLayout {
    params: LayoutParams,
    ids: Vec<String>,
    index: HashMap<String, usize>,
    pos: Vec<Vec2>,
    vel: Vec<Vec2>,
    pinned: Vec<bool>,
    links: Vec<(usize, usize)>,
    degree: Vec<u32>,
    alpha: f32,
    seed: u64,
    rng: u64,
}

impl ForceLayout {
    pub fn new(params: LayoutParams, seed: u64) -> Self {
        Self {
            params,
            ids: Vec::new(),
            index: HashMap::new(),
            pos: Vec::new(),
            vel: Vec::new(),
            pinned: Vec::new(),
            links: Vec::new(),
            degree: Vec::new(),
            alpha: 0.0,
            seed,
            rng: seed | 1,
        }
    }

    pub fn params(&self) -> &LayoutParams {
        &self.params
    }

    pub fn len(&self) -> usize {
        self.ids.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ids.is_empty()
    }

    pub fn alpha(&self) -> f32 {
        self.alpha
    }

    /// Still moving?
    pub fn is_running(&self) -> bool {
        self.alpha >= self.params.alpha_min
    }

    /// Warm the simulation back up (dragging a node, re-layout).
    pub fn reheat(&mut self, alpha: f32) {
        self.alpha = self.alpha.max(alpha.clamp(0.0, 1.0));
    }

    fn next_f32(&mut self) -> f32 {
        // xorshift64*
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let v = x.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 40;
        v as f32 / (1u64 << 24) as f32
    }

    /// Phyllotaxis spiral: evenly spread, deterministic starting points.
    fn spiral(i: usize, spacing: f32) -> Vec2 {
        let golden = std::f32::consts::PI * (3.0 - 5f32.sqrt());
        let r = spacing * (0.5 + i as f32).sqrt();
        let a = i as f32 * golden;
        Vec2::new(r * a.cos(), r * a.sin())
    }

    /// Bring the layout in line with `graph`: keep existing positions, drop
    /// nodes that are gone, and place new ones — around `anchor` (the node
    /// that was expanded) when it is given, else next to an already placed
    /// neighbour, else on a spiral. Returns how many nodes were added.
    pub fn sync(&mut self, graph: &GraphResult, anchor: Option<&str>) -> usize {
        let first = self.ids.is_empty();
        let old_index = std::mem::take(&mut self.index);
        let old_pos = std::mem::take(&mut self.pos);
        let old_vel = std::mem::take(&mut self.vel);
        let old_pinned = std::mem::take(&mut self.pinned);
        self.ids.clear();
        let mut fresh: Vec<usize> = Vec::new();
        for n in &graph.nodes {
            if self.index.contains_key(&n.id) {
                continue;
            }
            let i = self.ids.len();
            self.index.insert(n.id.clone(), i);
            self.ids.push(n.id.clone());
            match old_index.get(&n.id) {
                Some(&o) => {
                    self.pos.push(old_pos[o]);
                    self.vel.push(old_vel[o]);
                    self.pinned.push(old_pinned[o]);
                }
                None => {
                    self.pos.push(Vec2::ZERO);
                    self.vel.push(Vec2::ZERO);
                    self.pinned.push(false);
                    fresh.push(i);
                }
            }
        }
        self.rebuild_links(graph);
        if fresh.is_empty() {
            return 0;
        }
        let spacing = self.params.link_distance * 0.6;
        if first {
            for (k, &i) in fresh.iter().enumerate() {
                self.pos[i] = Self::spiral(k, spacing);
            }
            self.alpha = 1.0;
            return fresh.len();
        }
        let fresh_set: HashSet<usize> = fresh.iter().copied().collect();
        let anchor_pos = anchor
            .and_then(|a| self.index.get(a))
            .filter(|i| !fresh_set.contains(i))
            .map(|&i| self.pos[i]);
        // Where each fresh node goes: next to a placed neighbour (the anchor
        // first), else on the outer ring of the current picture.
        let mut neighbour: HashMap<usize, usize> = HashMap::new();
        for &(s, t) in &self.links {
            for (a, b) in [(s, t), (t, s)] {
                if fresh_set.contains(&a) && !fresh_set.contains(&b) {
                    let prefer = anchor.and_then(|x| self.index.get(x)) == Some(&b);
                    if prefer || !neighbour.contains_key(&a) {
                        neighbour.insert(a, b);
                    }
                }
            }
        }
        let placed = self.pos.len() - fresh.len();
        let centroid = self
            .pos
            .iter()
            .enumerate()
            .filter(|(i, _)| !fresh_set.contains(i))
            .fold(Vec2::ZERO, |acc, (_, p)| acc.plus(*p))
            .scale(1.0 / placed.max(1) as f32);
        let mut ring = 0usize;
        for (k, &i) in fresh.iter().enumerate() {
            let around = neighbour.get(&i).map(|&b| self.pos[b]).or(anchor_pos);
            let angle = (k as f32 * 2.399_963) + self.next_f32() * 0.3;
            let r = self.params.link_distance * (0.7 + 0.3 * self.next_f32());
            self.pos[i] = match around {
                Some(c) => c.plus(Vec2::new(r * angle.cos(), r * angle.sin())),
                None => {
                    ring += 1;
                    centroid.plus(Self::spiral(placed + ring, spacing))
                }
            };
        }
        self.reheat(0.45);
        fresh.len()
    }

    fn rebuild_links(&mut self, graph: &GraphResult) {
        self.links.clear();
        self.degree = vec![0; self.ids.len()];
        let mut seen: HashSet<(usize, usize)> = HashSet::new();
        for e in &graph.edges {
            let (Some(&s), Some(&t)) = (self.index.get(&e.source), self.index.get(&e.target))
            else {
                continue;
            };
            if s == t {
                continue;
            }
            let key = (s.min(t), s.max(t));
            if seen.insert(key) {
                self.links.push((s, t));
                self.degree[s] += 1;
                self.degree[t] += 1;
            }
        }
    }

    pub fn position(&self, id: &str) -> Option<Vec2> {
        self.index.get(id).map(|&i| self.pos[i])
    }

    /// (id, position) for every node, in graph order.
    pub fn positions(&self) -> impl Iterator<Item = (&str, Vec2)> {
        self.ids
            .iter()
            .map(String::as_str)
            .zip(self.pos.iter().copied())
    }

    /// Move a node (dragging) and pin it there.
    pub fn set_position(&mut self, id: &str, p: Vec2) {
        if let Some(&i) = self.index.get(id)
            && p.is_finite()
        {
            self.pos[i] = p;
            self.vel[i] = Vec2::ZERO;
            self.pinned[i] = true;
        }
    }

    pub fn is_pinned(&self, id: &str) -> bool {
        self.index.get(id).is_some_and(|&i| self.pinned[i])
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool) {
        if let Some(&i) = self.index.get(id) {
            self.pinned[i] = pinned;
        }
    }

    /// Throw every node back onto the spiral (pins released) and run from hot.
    pub fn relayout(&mut self) {
        self.rng = self.seed | 1;
        let spacing = self.params.link_distance * 0.6;
        for i in 0..self.pos.len() {
            self.pos[i] = Self::spiral(i, spacing);
            self.vel[i] = Vec2::ZERO;
            self.pinned[i] = false;
        }
        self.alpha = 1.0;
    }

    /// Bounding box of every node, or `None` when empty.
    pub fn bounds(&self) -> Option<super::viewport::Rect> {
        let mut it = self.pos.iter();
        let first = *it.next()?;
        let mut r = super::viewport::Rect {
            min: first,
            max: first,
        };
        for p in it {
            r.min.x = r.min.x.min(p.x);
            r.min.y = r.min.y.min(p.y);
            r.max.x = r.max.x.max(p.x);
            r.max.y = r.max.y.max(p.y);
        }
        Some(r)
    }

    /// Run until still or `max_ticks`; returns the ticks used.
    pub fn run(&mut self, max_ticks: usize) -> usize {
        let mut n = 0;
        while n < max_ticks && self.tick() {
            n += 1;
        }
        n
    }

    /// One simulation step. Returns false (and does nothing) once cool.
    pub fn tick(&mut self) -> bool {
        if !self.is_running() || self.ids.is_empty() {
            return false;
        }
        self.alpha += (0.0 - self.alpha) * self.params.alpha_decay;
        let alpha = self.alpha;
        self.apply_links(alpha);
        self.apply_charge(alpha);
        let g = self.params.gravity * alpha;
        let keep = 1.0 - self.params.velocity_decay;
        for i in 0..self.pos.len() {
            if self.pinned[i] {
                self.vel[i] = Vec2::ZERO;
                continue;
            }
            let p = self.pos[i];
            let mut v = self.vel[i].minus(p.scale(g)).scale(keep);
            // A runaway step (coincident nodes) must not fling a node away.
            let speed = v.len();
            let cap = self.params.link_distance * 2.0;
            if !speed.is_finite() {
                v = Vec2::ZERO;
            } else if speed > cap {
                v = v.scale(cap / speed);
            }
            self.vel[i] = v;
            self.pos[i] = p.plus(v);
        }
        true
    }

    fn jiggle(&mut self) -> f32 {
        (self.next_f32() - 0.5) * 1e-3
    }

    fn apply_links(&mut self, alpha: f32) {
        let dist = self.params.link_distance;
        for k in 0..self.links.len() {
            let (s, t) = self.links[k];
            let ds = self.degree[s].max(1) as f32;
            let dt = self.degree[t].max(1) as f32;
            let strength = 1.0 / ds.min(dt);
            let bias = ds / (ds + dt);
            let mut d = self.pos[t]
                .plus(self.vel[t])
                .minus(self.pos[s].plus(self.vel[s]));
            if d.x == 0.0 {
                d.x = self.jiggle();
            }
            if d.y == 0.0 {
                d.y = self.jiggle();
            }
            let l = d.len();
            let f = (l - dist) / l * alpha * strength;
            let d = d.scale(f);
            self.vel[t] = self.vel[t].minus(d.scale(bias));
            self.vel[s] = self.vel[s].plus(d.scale(1.0 - bias));
        }
    }

    fn apply_charge(&mut self, alpha: f32) {
        let n = self.pos.len();
        if n < 2 {
            return;
        }
        let tree = QuadTree::build(&self.pos);
        let strength = self.params.charge * alpha;
        let theta2 = self.params.theta * self.params.theta;
        let max2 = self.params.max_distance * self.params.max_distance;
        for i in 0..n {
            let f = tree.force(&self.pos, i, strength, theta2, max2);
            self.vel[i] = self.vel[i].plus(f);
        }
    }

    /// Total kinetic energy (tests; "is it settling?").
    pub fn energy(&self) -> f32 {
        self.vel.iter().map(|v| v.x * v.x + v.y * v.y).sum()
    }
}

/// Barnes–Hut quadtree over positions.
struct QuadTree {
    cells: Vec<Cell>,
}

struct Cell {
    size: f32,
    /// Center of mass and node count.
    cx: f32,
    cy: f32,
    mass: f32,
    children: [Option<usize>; 4],
    /// Leaf points (one, or several coincident/deep ones).
    points: Vec<usize>,
}

const MAX_DEPTH: u32 = 24;

impl QuadTree {
    fn build(pos: &[Vec2]) -> Self {
        let mut min = Vec2::new(f32::MAX, f32::MAX);
        let mut max = Vec2::new(f32::MIN, f32::MIN);
        for p in pos {
            min.x = min.x.min(p.x);
            min.y = min.y.min(p.y);
            max.x = max.x.max(p.x);
            max.y = max.y.max(p.y);
        }
        let size = (max.x - min.x).max(max.y - min.y).max(1.0) * 1.0001;
        let mut tree = QuadTree { cells: Vec::new() };
        let mut idx: Vec<usize> = (0..pos.len()).collect();
        tree.insert(pos, &mut idx, min.x, min.y, size, 0);
        tree
    }

    fn insert(
        &mut self,
        pos: &[Vec2],
        idx: &mut [usize],
        x0: f32,
        y0: f32,
        size: f32,
        depth: u32,
    ) -> usize {
        let mass = idx.len() as f32;
        let (sx, sy) = idx
            .iter()
            .fold((0.0, 0.0), |(x, y), &i| (x + pos[i].x, y + pos[i].y));
        let id = self.cells.len();
        self.cells.push(Cell {
            size,
            cx: sx / mass,
            cy: sy / mass,
            mass,
            children: [None; 4],
            points: Vec::new(),
        });
        if idx.len() == 1 || depth >= MAX_DEPTH || size < 1e-3 {
            self.cells[id].points = idx.to_vec();
            return id;
        }
        let half = size / 2.0;
        let (mx, my) = (x0 + half, y0 + half);
        let quadrant = |p: Vec2| (usize::from(p.x >= mx)) | (usize::from(p.y >= my) << 1);
        idx.sort_by_key(|&i| quadrant(pos[i]));
        let mut start = 0;
        for q in 0..4 {
            let end = start
                + idx[start..]
                    .iter()
                    .take_while(|&&i| quadrant(pos[i]) == q)
                    .count();
            if end > start {
                let qx = if q & 1 == 1 { mx } else { x0 };
                let qy = if q & 2 == 2 { my } else { y0 };
                let child = self.insert(pos, &mut idx[start..end], qx, qy, half, depth + 1);
                self.cells[id].children[q] = Some(child);
            }
            start = end;
        }
        id
    }

    fn force(&self, pos: &[Vec2], i: usize, strength: f32, theta2: f32, max2: f32) -> Vec2 {
        let p = pos[i];
        let mut f = Vec2::ZERO;
        let mut stack = vec![0usize];
        while let Some(c) = stack.pop() {
            let cell = &self.cells[c];
            let dx = cell.cx - p.x;
            let dy = cell.cy - p.y;
            let mut l = dx * dx + dy * dy;
            let leaf = cell.children.iter().all(Option::is_none);
            if !leaf && cell.size * cell.size / l.max(1e-9) < theta2 {
                if l < max2 {
                    l = l.max(1.0);
                    f.x += dx * strength * cell.mass / l;
                    f.y += dy * strength * cell.mass / l;
                }
                continue;
            }
            if leaf {
                for &j in &cell.points {
                    if j == i {
                        continue;
                    }
                    let mut dx = pos[j].x - p.x;
                    let mut dy = pos[j].y - p.y;
                    if dx == 0.0 && dy == 0.0 {
                        // Coincident: push apart along a per-pair direction.
                        let a = ((i * 7919 + j * 104_729) % 628) as f32 / 100.0;
                        dx = a.cos() * 0.01;
                        dy = a.sin() * 0.01;
                    }
                    let l = dx * dx + dy * dy;
                    if l >= max2 {
                        continue;
                    }
                    let l = l.max(1.0);
                    f.x += dx * strength / l;
                    f.y += dy * strength / l;
                }
                continue;
            }
            stack.extend(cell.children.iter().flatten());
        }
        f
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph::result::{GraphEdge, GraphNode};
    use serde_json::Map;

    fn graph(nodes: usize, edges: &[(usize, usize)]) -> GraphResult {
        let mut g = GraphResult::default();
        for i in 0..nodes {
            g.upsert_node(GraphNode {
                id: format!("n:{i}"),
                labels: vec![],
                properties: Map::new(),
                rows: vec![i],
            });
        }
        for (k, (s, t)) in edges.iter().enumerate() {
            g.upsert_edge(GraphEdge {
                id: format!("e:{k}"),
                label: None,
                source: format!("n:{s}"),
                target: format!("n:{t}"),
                properties: Map::new(),
                rows: vec![],
            });
        }
        g
    }

    #[test]
    fn deterministic_for_a_seed() {
        let g = graph(30, &(0..29).map(|i| (i, i + 1)).collect::<Vec<_>>());
        let run = || {
            let mut l = ForceLayout::new(LayoutParams::default(), 7);
            l.sync(&g, None);
            l.run(500);
            l.positions().map(|(_, p)| p).collect::<Vec<_>>()
        };
        assert_eq!(run(), run());
    }

    #[test]
    fn settles_with_linked_nodes_near_rest_length() {
        let g = graph(2, &[(0, 1)]);
        let mut l = ForceLayout::new(LayoutParams::default(), 1);
        assert_eq!(l.sync(&g, None), 2);
        let ticks = l.run(2000);
        assert!(ticks < 2000, "cools and stops");
        assert!(!l.is_running());
        let d = l.position("n:0").unwrap().dist(l.position("n:1").unwrap());
        assert!(d > 40.0 && d < 400.0, "distance {d}");
        assert!(!l.tick(), "a cold layout does not move");
    }

    #[test]
    fn unlinked_nodes_repel() {
        let g = graph(10, &[]);
        let mut l = ForceLayout::new(LayoutParams::default(), 3);
        l.sync(&g, None);
        l.run(600);
        let pts: Vec<Vec2> = l.positions().map(|(_, p)| p).collect();
        for i in 0..pts.len() {
            for j in i + 1..pts.len() {
                assert!(pts[i].dist(pts[j]) > 10.0, "{i} and {j} overlap");
            }
        }
        assert!(pts.iter().all(|p| p.is_finite()));
    }

    #[test]
    fn coincident_nodes_separate_without_nan() {
        let g = graph(5, &[(0, 1)]);
        let mut l = ForceLayout::new(LayoutParams::default(), 3);
        l.sync(&g, None);
        for i in 0..5 {
            l.set_position(&format!("n:{i}"), Vec2::ZERO);
            l.set_pinned(&format!("n:{i}"), false);
        }
        l.reheat(1.0);
        l.run(300);
        let pts: Vec<Vec2> = l.positions().map(|(_, p)| p).collect();
        assert!(pts.iter().all(|p| p.is_finite()));
        assert!(pts[0].dist(pts[2]) > 1.0);
    }

    #[test]
    fn expansion_keeps_existing_positions_and_places_new_nodes_near_the_anchor() {
        let mut g = graph(3, &[(0, 1), (1, 2)]);
        let mut l = ForceLayout::new(LayoutParams::default(), 5);
        l.sync(&g, None);
        l.run(1000);
        let before: Vec<Vec2> = l.positions().map(|(_, p)| p).collect();
        // Expand n:2 → two new neighbours.
        for k in 3..5 {
            g.upsert_node(GraphNode {
                id: format!("n:{k}"),
                labels: vec![],
                properties: Map::new(),
                rows: vec![],
            });
            g.upsert_edge(GraphEdge {
                id: format!("x:{k}"),
                label: None,
                source: "n:2".into(),
                target: format!("n:{k}"),
                properties: Map::new(),
                rows: vec![],
            });
        }
        assert_eq!(l.sync(&g, Some("n:2")), 2);
        let after: Vec<Vec2> = l.positions().take(3).map(|(_, p)| p).collect();
        assert_eq!(before, after, "sync itself never moves placed nodes");
        let anchor = l.position("n:2").unwrap();
        for k in 3..5 {
            let p = l.position(&format!("n:{k}")).unwrap();
            assert!(p.dist(anchor) < 200.0, "new node starts near its anchor");
        }
        assert!(l.is_running(), "expansion reheats");
        l.run(1000);
        assert!(
            l.position("n:0").unwrap().dist(before[0]) < 150.0,
            "the old picture stays roughly where it was"
        );
    }

    #[test]
    fn pinned_nodes_stay_put_and_removed_nodes_go() {
        let g = graph(4, &[(0, 1), (1, 2), (2, 3)]);
        let mut l = ForceLayout::new(LayoutParams::default(), 9);
        l.sync(&g, None);
        l.set_position("n:0", Vec2::new(500.0, 500.0));
        l.reheat(1.0);
        l.run(300);
        assert_eq!(l.position("n:0"), Some(Vec2::new(500.0, 500.0)));
        assert!(l.is_pinned("n:0"));
        let smaller = graph(2, &[(0, 1)]);
        l.sync(&smaller, None);
        assert_eq!(l.len(), 2);
        assert!(l.position("n:3").is_none());
        assert_eq!(l.position("n:0"), Some(Vec2::new(500.0, 500.0)));
        l.relayout();
        assert!(!l.is_pinned("n:0"));
    }

    #[test]
    fn large_graph_ticks_quickly_and_stays_finite() {
        let n = 2000;
        let edges: Vec<(usize, usize)> = (1..n).map(|i| (i, (i * 7) % i)).collect();
        let g = graph(n, &edges);
        let mut l = ForceLayout::new(LayoutParams::default(), 11);
        l.sync(&g, None);
        for _ in 0..20 {
            l.tick();
        }
        assert!(l.positions().all(|(_, p)| p.is_finite()));
        let b = l.bounds().unwrap();
        assert!(b.width() > 100.0 && b.width() < 100_000.0);
    }

    #[test]
    fn self_loops_and_dangling_edges_are_ignored() {
        let mut g = graph(2, &[(0, 0), (0, 1)]);
        g.upsert_edge(GraphEdge {
            id: "dangling".into(),
            label: None,
            source: "n:0".into(),
            target: "n:404".into(),
            properties: Map::new(),
            rows: vec![],
        });
        let mut l = ForceLayout::new(LayoutParams::default(), 2);
        l.sync(&g, None);
        l.run(500);
        assert!(l.positions().all(|(_, p)| p.is_finite()));
        assert!(
            ForceLayout::new(LayoutParams::default(), 0)
                .bounds()
                .is_none()
        );
    }
}
