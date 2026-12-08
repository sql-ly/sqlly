//! Pan/zoom transform between layout ("world") coordinates and the canvas
//! ("screen", pixels relative to the canvas origin), plus edge geometry and
//! hit testing for the graph result view.

use super::layout::Vec2;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Rect {
    pub min: Vec2,
    pub max: Vec2,
}

impl Rect {
    pub fn width(&self) -> f32 {
        self.max.x - self.min.x
    }

    pub fn height(&self) -> f32 {
        self.max.y - self.min.y
    }

    pub fn center(&self) -> Vec2 {
        Vec2::new(
            (self.min.x + self.max.x) / 2.0,
            (self.min.y + self.max.y) / 2.0,
        )
    }

    pub fn contains(&self, p: Vec2) -> bool {
        p.x >= self.min.x && p.x <= self.max.x && p.y >= self.min.y && p.y <= self.max.y
    }

    pub fn inflate(&self, by: f32) -> Rect {
        Rect {
            min: Vec2::new(self.min.x - by, self.min.y - by),
            max: Vec2::new(self.max.x + by, self.max.y + by),
        }
    }
}

pub const MIN_ZOOM: f32 = 0.05;
pub const MAX_ZOOM: f32 = 6.0;

/// `screen = world * zoom + offset`.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Viewport {
    pub offset: Vec2,
    pub zoom: f32,
}

impl Default for Viewport {
    fn default() -> Self {
        Self {
            offset: Vec2::ZERO,
            zoom: 1.0,
        }
    }
}

impl Viewport {
    pub fn world_to_screen(&self, p: Vec2) -> Vec2 {
        p.scale(self.zoom).plus(self.offset)
    }

    pub fn screen_to_world(&self, s: Vec2) -> Vec2 {
        s.minus(self.offset).scale(1.0 / self.zoom)
    }

    pub fn pan_by(&mut self, d: Vec2) {
        self.offset = self.offset.plus(d);
    }

    /// Zoom by `factor`, keeping the world point under `anchor` fixed.
    pub fn zoom_at(&mut self, factor: f32, anchor: Vec2) {
        if !factor.is_finite() || factor <= 0.0 {
            return;
        }
        let w = self.screen_to_world(anchor);
        self.zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        self.offset = anchor.minus(w.scale(self.zoom));
    }

    /// Show all of `world` inside a `screen`-sized canvas with `padding`
    /// pixels to spare. Never zooms in past 1.5× (a two-node graph should
    /// not fill the screen).
    pub fn fit(&mut self, world: Rect, screen: Vec2, padding: f32) {
        let avail_w = (screen.x - 2.0 * padding).max(1.0);
        let avail_h = (screen.y - 2.0 * padding).max(1.0);
        let zx = avail_w / world.width().max(1.0);
        let zy = avail_h / world.height().max(1.0);
        self.zoom = zx.min(zy).clamp(MIN_ZOOM, 1.5);
        let c = world.center();
        self.offset = Vec2::new(screen.x / 2.0, screen.y / 2.0).minus(c.scale(self.zoom));
    }

    /// The nearest node whose disc (world `radius`) contains `at` (screen),
    /// with a few pixels of slack for small nodes.
    pub fn hit_node<'a>(
        &self,
        at: Vec2,
        nodes: impl Iterator<Item = (&'a str, Vec2, f32)>,
    ) -> Option<&'a str> {
        let mut best: Option<(&str, f32)> = None;
        for (id, p, r) in nodes {
            let d = self.world_to_screen(p).dist(at);
            let reach = r * self.zoom + 3.0;
            if d <= reach && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((id, d));
            }
        }
        best.map(|(id, _)| id)
    }

    /// The nearest edge within `tolerance` pixels of `at`, given each edge's
    /// screen-space curve ([`edge_curve`]).
    pub fn hit_edge<'a>(
        &self,
        at: Vec2,
        edges: impl Iterator<Item = (&'a str, [Vec2; 3])>,
        tolerance: f32,
    ) -> Option<&'a str> {
        let mut best: Option<(&str, f32)> = None;
        for (id, curve) in edges {
            let d = distance_to_curve(at, curve);
            if d <= tolerance && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((id, d));
            }
        }
        best.map(|(id, _)| id)
    }
}

/// A quadratic curve from `a` to `b` bowed sideways by `bend` (pixels;
/// 0 = straight). Parallel edges between the same two nodes get different
/// bends so they do not draw on top of each other.
pub fn edge_curve(a: Vec2, b: Vec2, bend: f32) -> [Vec2; 3] {
    let mid = Vec2::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0);
    let d = b.minus(a);
    let len = d.len();
    if len < 1e-3 || bend == 0.0 {
        return [a, mid, b];
    }
    let normal = Vec2::new(-d.y / len, d.x / len);
    [a, mid.plus(normal.scale(bend)), b]
}

pub fn curve_point(c: [Vec2; 3], t: f32) -> Vec2 {
    let u = 1.0 - t;
    c[0].scale(u * u)
        .plus(c[1].scale(2.0 * u * t))
        .plus(c[2].scale(t * t))
}

/// Direction of travel at `t` (unnormalized).
pub fn curve_tangent(c: [Vec2; 3], t: f32) -> Vec2 {
    c[1].minus(c[0])
        .scale(2.0 * (1.0 - t))
        .plus(c[2].minus(c[1]).scale(2.0 * t))
}

fn distance_to_segment(p: Vec2, a: Vec2, b: Vec2) -> f32 {
    let ab = b.minus(a);
    let l2 = ab.x * ab.x + ab.y * ab.y;
    if l2 < 1e-9 {
        return p.dist(a);
    }
    let t = ((p.x - a.x) * ab.x + (p.y - a.y) * ab.y) / l2;
    let t = t.clamp(0.0, 1.0);
    p.dist(a.plus(ab.scale(t)))
}

pub fn distance_to_curve(p: Vec2, c: [Vec2; 3]) -> f32 {
    const STEPS: usize = 12;
    let mut best = f32::MAX;
    let mut prev = c[0];
    for k in 1..=STEPS {
        let next = curve_point(c, k as f32 / STEPS as f32);
        best = best.min(distance_to_segment(p, prev, next));
        prev = next;
    }
    best
}

/// Sideways offset for each edge so parallel edges fan out: the k-th of n
/// edges between the same unordered pair gets `(k - (n-1)/2) * spacing`,
/// with the sign flipped for edges that run the other way (so a→b and b→a
/// separate too). Single edges are straight.
pub fn edge_bends(endpoints: &[(&str, &str)], spacing: f32) -> Vec<f32> {
    use std::collections::HashMap;
    let mut groups: HashMap<(&str, &str), Vec<usize>> = HashMap::new();
    for (i, &(s, t)) in endpoints.iter().enumerate() {
        let key = if s <= t { (s, t) } else { (t, s) };
        groups.entry(key).or_default().push(i);
    }
    let mut out = vec![0.0; endpoints.len()];
    for ((lo, _), members) in groups {
        let n = members.len();
        if n < 2 {
            continue;
        }
        for (k, &i) in members.iter().enumerate() {
            let off = (k as f32 - (n as f32 - 1.0) / 2.0) * spacing;
            // Normals of a→b and b→a point opposite ways; undo that.
            let flip = if endpoints[i].0 == lo { 1.0 } else { -1.0 };
            out[i] = off * flip;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transform_round_trips_and_zoom_keeps_the_anchor() {
        let mut v = Viewport::default();
        v.pan_by(Vec2::new(100.0, 50.0));
        let w = Vec2::new(10.0, -20.0);
        let s = v.world_to_screen(w);
        assert_eq!(v.screen_to_world(s), w);
        let anchor = Vec2::new(300.0, 200.0);
        let under = v.screen_to_world(anchor);
        v.zoom_at(2.0, anchor);
        assert_eq!(v.zoom, 2.0);
        let again = v.screen_to_world(anchor);
        assert!(under.dist(again) < 1e-3);
        v.zoom_at(1e9, anchor);
        assert_eq!(v.zoom, MAX_ZOOM);
        v.zoom_at(f32::NAN, anchor);
        assert_eq!(v.zoom, MAX_ZOOM);
    }

    #[test]
    fn fit_centers_and_caps_zoom() {
        let mut v = Viewport::default();
        let world = Rect {
            min: Vec2::new(-1000.0, -500.0),
            max: Vec2::new(1000.0, 500.0),
        };
        v.fit(world, Vec2::new(800.0, 600.0), 20.0);
        let c = v.world_to_screen(world.center());
        assert!(c.dist(Vec2::new(400.0, 300.0)) < 1e-3);
        assert!(v.world_to_screen(world.min).x >= 19.0);
        let tiny = Rect {
            min: Vec2::ZERO,
            max: Vec2::new(1.0, 1.0),
        };
        v.fit(tiny, Vec2::new(800.0, 600.0), 20.0);
        assert_eq!(v.zoom, 1.5);
    }

    #[test]
    fn hits_pick_the_nearest() {
        let v = Viewport::default();
        let nodes = [
            ("a", Vec2::new(0.0, 0.0), 10.0),
            ("b", Vec2::new(15.0, 0.0), 10.0),
        ];
        assert_eq!(
            v.hit_node(Vec2::new(11.0, 0.0), nodes.iter().copied()),
            Some("b")
        );
        assert_eq!(
            v.hit_node(Vec2::new(100.0, 0.0), nodes.iter().copied()),
            None
        );
        let straight = edge_curve(Vec2::ZERO, Vec2::new(100.0, 0.0), 0.0);
        let bent = edge_curve(Vec2::ZERO, Vec2::new(100.0, 0.0), 30.0);
        let edges = [("s", straight), ("c", bent)];
        assert_eq!(
            v.hit_edge(Vec2::new(50.0, 1.0), edges.iter().copied(), 4.0),
            Some("s")
        );
        assert_eq!(
            v.hit_edge(Vec2::new(50.0, 15.0), edges.iter().copied(), 4.0),
            Some("c"),
            "a bend of 30 puts the curve's midpoint 15 px off the chord"
        );
    }

    #[test]
    fn parallel_edges_fan_out() {
        let bends = edge_bends(&[("a", "b"), ("b", "a"), ("a", "c")], 20.0);
        assert_eq!(bends[2], 0.0);
        let ab = edge_curve(Vec2::ZERO, Vec2::new(100.0, 0.0), bends[0]);
        let ba = edge_curve(Vec2::new(100.0, 0.0), Vec2::ZERO, bends[1]);
        assert!(
            (ab[1].y - ba[1].y).abs() > 15.0,
            "a→b and b→a bow to different sides: {:?} {:?}",
            ab[1],
            ba[1]
        );
        let t = curve_tangent(ab, 0.5);
        assert!(t.x > 0.0);
    }
}
