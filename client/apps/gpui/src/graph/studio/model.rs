//! The Studio's view model: camera math, hit testing, edge geometry,
//! keyboard navigation order, label level of detail, the read-only gate and
//! request bookkeeping. No GPUI types, so all of it is unit tested.

use std::collections::BTreeMap;

#[cfg(not(target_arch = "wasm32"))]
pub(crate) use std::time::Instant;
#[cfg(target_arch = "wasm32")]
pub(crate) use web_time::Instant;

use sqlly_intel::graph::studio::scene::{ExpansionId, RequestTicket};
use sqlly_lang::sqlmodel::DatabaseType;

/// Node radius in world units (the canvas paints world units as px at zoom 1).
pub const NODE_RADIUS: f32 = 18.0;
/// Smallest on-screen radius a node is hit-tested with, whatever the zoom
/// (spec §4: minimum hit areas).
pub const MIN_HIT_RADIUS_PX: f32 = 9.0;
/// How close (screen px) the pointer must be to an edge to pick it.
pub const EDGE_HIT_TOLERANCE_PX: f32 = 6.0;
/// Pointer travel (screen px) before a press becomes a drag, so a click
/// never nudges a node (spec §4: no accidental movement during selection).
pub const DRAG_THRESHOLD_PX: f32 = 4.0;
pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 4.0;
pub const ZOOM_STEP: f32 = 1.2;
/// Below this zoom only selected, hovered and focused nodes keep labels.
pub const LABEL_ZOOM: f32 = 0.55;
/// Below this zoom edge labels are never painted.
pub const EDGE_LABEL_ZOOM: f32 = 0.9;
/// Longest caption painted on the canvas before it is cut with an ellipsis
/// (the tooltip shows the whole text).
pub const LABEL_MAX_CHARS: usize = 24;
/// Spacing between parallel edges, world units.
const PARALLEL_SPACING: f32 = 22.0;

pub fn clamp_zoom(z: f32) -> f32 {
    if z.is_finite() {
        z.clamp(MIN_ZOOM, MAX_ZOOM)
    } else {
        1.0
    }
}

/// World ↔ canvas-local screen transform: `screen = world * zoom + pan`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Camera {
    pub pan: (f32, f32),
    pub zoom: f32,
}

impl Default for Camera {
    fn default() -> Self {
        Self {
            pan: (0.0, 0.0),
            zoom: 1.0,
        }
    }
}

impl Camera {
    pub fn to_screen(self, w: (f32, f32)) -> (f32, f32) {
        (w.0 * self.zoom + self.pan.0, w.1 * self.zoom + self.pan.1)
    }

    pub fn to_world(self, s: (f32, f32)) -> (f32, f32) {
        let z = if self.zoom.abs() < f32::EPSILON {
            1.0
        } else {
            self.zoom
        };
        ((s.0 - self.pan.0) / z, (s.1 - self.pan.1) / z)
    }

    /// Zoom to `new` keeping the world point under `anchor` (canvas-local
    /// px) where it is: the cursor for wheel and pinch, the centre for keys.
    pub fn zoom_about(&mut self, new: f32, anchor: (f32, f32)) {
        let new = clamp_zoom(new);
        self.pan = crate::er_layout::zoom_about(anchor, self.pan, self.zoom, new);
        self.zoom = new;
    }

    /// The camera that shows `rect` centred in a `view` (w, h) with `margin`
    /// px around it. Never zooms in past 1.5 so a single node is not huge.
    pub fn fit(rect: WorldRect, view: (f32, f32), margin: f32) -> Camera {
        let w = (rect.max.0 - rect.min.0).max(1.0);
        let h = (rect.max.1 - rect.min.1).max(1.0);
        let avail = (
            (view.0 - 2.0 * margin).max(1.0),
            (view.1 - 2.0 * margin).max(1.0),
        );
        let zoom = clamp_zoom((avail.0 / w).min(avail.1 / h).min(1.5));
        let centre = (
            (rect.min.0 + rect.max.0) / 2.0,
            (rect.min.1 + rect.max.1) / 2.0,
        );
        Camera {
            zoom,
            pan: (
                view.0 / 2.0 - centre.0 * zoom,
                view.1 / 2.0 - centre.1 * zoom,
            ),
        }
    }
}

/// An axis-aligned world rectangle.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorldRect {
    pub min: (f32, f32),
    pub max: (f32, f32),
}

impl WorldRect {
    /// Bounds of `points` grown by `pad`; `None` for no points.
    pub fn around(points: impl IntoIterator<Item = (f32, f32)>, pad: f32) -> Option<WorldRect> {
        let mut it = points.into_iter();
        let first = it.next()?;
        let mut r = WorldRect {
            min: first,
            max: first,
        };
        for p in it {
            r.min = (r.min.0.min(p.0), r.min.1.min(p.1));
            r.max = (r.max.0.max(p.0), r.max.1.max(p.1));
        }
        r.min = (r.min.0 - pad, r.min.1 - pad);
        r.max = (r.max.0 + pad, r.max.1 + pad);
        Some(r)
    }

    /// Normalized rectangle between two corners (a rubber band).
    pub fn between(a: (f32, f32), b: (f32, f32)) -> WorldRect {
        WorldRect {
            min: (a.0.min(b.0), a.1.min(b.1)),
            max: (a.0.max(b.0), a.1.max(b.1)),
        }
    }

    pub fn contains(&self, p: (f32, f32)) -> bool {
        p.0 >= self.min.0 && p.0 <= self.max.0 && p.1 >= self.min.1 && p.1 <= self.max.1
    }
}

/// How one edge is drawn, in world units.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum EdgeGeom {
    Straight {
        start: (f32, f32),
        end: (f32, f32),
    },
    /// Quadratic curve through `ctrl` (parallel edges).
    Curve {
        start: (f32, f32),
        ctrl: (f32, f32),
        end: (f32, f32),
    },
    /// A self-loop: a circle touching the node.
    Loop {
        centre: (f32, f32),
        radius: f32,
    },
}

impl EdgeGeom {
    /// Where the arrowhead sits and the direction it points (unit vector).
    pub fn arrow(&self) -> Option<((f32, f32), (f32, f32))> {
        let (tip, from) = match *self {
            EdgeGeom::Straight { start, end } => (end, start),
            EdgeGeom::Curve { ctrl, end, .. } => (end, ctrl),
            EdgeGeom::Loop { .. } => return None,
        };
        let d = (tip.0 - from.0, tip.1 - from.1);
        let len = (d.0 * d.0 + d.1 * d.1).sqrt();
        (len > 0.5).then(|| (tip, (d.0 / len, d.1 / len)))
    }

    /// Mid point, where a label or a type badge goes.
    pub fn midpoint(&self) -> (f32, f32) {
        match *self {
            EdgeGeom::Straight { start, end } => ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0),
            EdgeGeom::Curve { start, ctrl, end } => quad_point(start, ctrl, end, 0.5),
            EdgeGeom::Loop { centre, radius } => (centre.0, centre.1 - radius),
        }
    }

    /// Polyline approximation (for hit testing and painting dashes).
    pub fn polyline(&self) -> Vec<(f32, f32)> {
        match *self {
            EdgeGeom::Straight { start, end } => vec![start, end],
            EdgeGeom::Curve { start, ctrl, end } => (0..=16)
                .map(|i| quad_point(start, ctrl, end, i as f32 / 16.0))
                .collect(),
            EdgeGeom::Loop { centre, radius } => (0..=24)
                .map(|i| {
                    let a = i as f32 / 24.0 * std::f32::consts::TAU;
                    (centre.0 + radius * a.cos(), centre.1 + radius * a.sin())
                })
                .collect(),
        }
    }

    pub fn map(&self, f: impl Fn((f32, f32)) -> (f32, f32)) -> EdgeGeom {
        match *self {
            EdgeGeom::Straight { start, end } => EdgeGeom::Straight {
                start: f(start),
                end: f(end),
            },
            EdgeGeom::Curve { start, ctrl, end } => EdgeGeom::Curve {
                start: f(start),
                ctrl: f(ctrl),
                end: f(end),
            },
            EdgeGeom::Loop { centre, radius } => {
                let c = f(centre);
                let edge = f((centre.0 + radius, centre.1));
                EdgeGeom::Loop {
                    centre: c,
                    radius: (edge.0 - c.0).abs(),
                }
            }
        }
    }
}

fn quad_point(a: (f32, f32), c: (f32, f32), b: (f32, f32), t: f32) -> (f32, f32) {
    let u = 1.0 - t;
    (
        u * u * a.0 + 2.0 * u * t * c.0 + t * t * b.0,
        u * u * a.1 + 2.0 * u * t * c.1 + t * t * b.1,
    )
}

/// Geometry of edge `index` of `count` edges between the same two nodes
/// (`Scene::parallel_index`, G07). `flip` is true when this edge's stored
/// direction runs against the pair's canonical order, so A→B and B→A
/// edges bend to opposite sides instead of overlapping. Ends stop at the
/// node rims so arrowheads stay visible.
pub fn edge_geometry(
    source: (f32, f32),
    target: (f32, f32),
    (index, count): (usize, usize),
    flip: bool,
    radius: (f32, f32),
) -> EdgeGeom {
    let d = (target.0 - source.0, target.1 - source.1);
    let len = (d.0 * d.0 + d.1 * d.1).sqrt();
    if len < 0.01 {
        // Self-loop (or two nodes on the same spot): loops stack outward.
        let r = radius.0 * 0.75 + index as f32 * 7.0;
        return EdgeGeom::Loop {
            centre: (
                source.0 + radius.0 * 0.7,
                source.1 - radius.0 * 0.7 - r * 0.6,
            ),
            radius: r,
        };
    }
    let unit = (d.0 / len, d.1 / len);
    let start = (source.0 + unit.0 * radius.0, source.1 + unit.1 * radius.0);
    let end = (target.0 - unit.0 * radius.1, target.1 - unit.1 * radius.1);
    let count = count.max(1);
    let offset = (index as f32 - (count as f32 - 1.0) / 2.0) * PARALLEL_SPACING;
    if offset.abs() < 0.01 {
        return EdgeGeom::Straight { start, end };
    }
    let sign = if flip { -1.0 } else { 1.0 };
    let normal = (-unit.1 * sign, unit.0 * sign);
    let mid = ((start.0 + end.0) / 2.0, (start.1 + end.1) / 2.0);
    // The control point sits at twice the offset so the curve's apex is at
    // `offset` from the chord.
    EdgeGeom::Curve {
        start,
        ctrl: (
            mid.0 + normal.0 * offset * 2.0,
            mid.1 + normal.1 * offset * 2.0,
        ),
        end,
    }
}

fn dist_to_segment(p: (f32, f32), a: (f32, f32), b: (f32, f32)) -> f32 {
    let ab = (b.0 - a.0, b.1 - a.1);
    let len2 = ab.0 * ab.0 + ab.1 * ab.1;
    let t = if len2 < f32::EPSILON {
        0.0
    } else {
        (((p.0 - a.0) * ab.0 + (p.1 - a.1) * ab.1) / len2).clamp(0.0, 1.0)
    };
    let q = (a.0 + ab.0 * t, a.1 + ab.1 * t);
    ((p.0 - q.0).powi(2) + (p.1 - q.1).powi(2)).sqrt()
}

/// Distance from `p` to the drawn edge (same units as both).
pub fn distance_to_edge(p: (f32, f32), geom: &EdgeGeom) -> f32 {
    geom.polyline()
        .windows(2)
        .map(|w| dist_to_segment(p, w[0], w[1]))
        .fold(f32::INFINITY, f32::min)
}

/// A node as the hit tester sees it (world units).
#[derive(Debug, Clone, PartialEq)]
pub struct HitNode {
    pub position: (f32, f32),
    pub radius: f32,
}

/// The topmost node under a canvas-local screen point. Nodes later in the
/// slice are drawn on top, so the scan runs backwards. The hit radius never
/// drops below [`MIN_HIT_RADIUS_PX`] on screen.
pub fn hit_node(nodes: &[HitNode], camera: &Camera, screen: (f32, f32)) -> Option<usize> {
    (0..nodes.len()).rev().find(|&i| {
        let n = &nodes[i];
        let c = camera.to_screen(n.position);
        let r = (n.radius * camera.zoom).max(MIN_HIT_RADIUS_PX);
        (screen.0 - c.0).powi(2) + (screen.1 - c.1).powi(2) <= r * r
    })
}

/// The edge nearest a canvas-local screen point within the tolerance.
pub fn hit_edge(edges: &[EdgeGeom], camera: &Camera, screen: (f32, f32)) -> Option<usize> {
    let mut best: Option<(usize, f32)> = None;
    for (i, geom) in edges.iter().enumerate() {
        let on_screen = geom.map(|p| camera.to_screen(p));
        let d = distance_to_edge(screen, &on_screen);
        if d <= EDGE_HIT_TOLERANCE_PX && best.is_none_or(|(_, bd)| d < bd) {
            best = Some((i, d));
        }
    }
    best.map(|(i, _)| i)
}

/// Font size of edge labels on screen for the theme font size and zoom.
pub fn edge_label_font(font_size: f32, zoom: f32) -> f32 {
    (font_size * 0.82 * zoom.clamp(0.75, 1.3)).max(9.0)
}

/// An edge label's on-screen box: centred on the edge's midpoint, as the
/// canvas paints it. The width is estimated from the character count, a
/// little generously, so a click anywhere on the text lands inside.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LabelBox {
    pub centre: (f32, f32),
    pub half: (f32, f32),
}

impl LabelBox {
    pub fn new(centre: (f32, f32), text: &str, font: f32) -> Self {
        let w = text.chars().count() as f32 * font * 0.9 * 0.6 + 6.0;
        Self {
            centre,
            half: (w / 2.0, font * 0.7),
        }
    }

    fn contains(&self, p: (f32, f32)) -> bool {
        (p.0 - self.centre.0).abs() <= self.half.0 && (p.1 - self.centre.1).abs() <= self.half.1
    }
}

/// The topmost label under a screen point (labels painted later win).
pub fn hit_label(labels: &[LabelBox], screen: (f32, f32)) -> Option<usize> {
    (0..labels.len())
        .rev()
        .find(|&i| labels[i].contains(screen))
}

/// Nodes whose centre lies inside a screen-space rubber band.
pub fn nodes_in_band(
    nodes: &[HitNode],
    camera: &Camera,
    a: (f32, f32),
    b: (f32, f32),
) -> Vec<usize> {
    let band = WorldRect::between(camera.to_world(a), camera.to_world(b));
    nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| band.contains(n.position))
        .map(|(i, _)| i)
        .collect()
}

/// Cut `text` to `max` characters with an ellipsis. The flag says whether
/// it was cut (the canvas then offers the whole caption as a tooltip).
pub fn truncate_label(text: &str, max: usize) -> (String, bool) {
    let flat: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if flat.chars().count() <= max {
        return (flat, false);
    }
    let cut: String = flat.chars().take(max.saturating_sub(1)).collect();
    (format!("{}…", cut.trim_end()), true)
}

/// Whether a node's caption is painted at this zoom.
pub fn shows_label(zoom: f32, emphasized: bool) -> bool {
    emphasized || zoom >= LABEL_ZOOM
}

/// Keyboard reading order (G31): top to bottom in bands one node tall,
/// left to right inside a band, ties by id. Stable for a given layout.
pub fn reading_order(nodes: &[(String, (f32, f32))]) -> Vec<String> {
    let band = NODE_RADIUS * 2.0;
    let mut v: Vec<(i64, f32, &String)> = nodes
        .iter()
        .map(|(id, (x, y))| ((y / band).floor() as i64, *x, id))
        .collect();
    v.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then(a.1.total_cmp(&b.1))
            .then_with(|| a.2.cmp(b.2))
    });
    v.into_iter().map(|(_, _, id)| id.clone()).collect()
}

/// Next (or previous) id in `order` after `current`, wrapping. With no
/// current node Tab starts at the first and Shift+Tab at the last.
pub fn step_in_order(order: &[String], current: Option<&str>, forward: bool) -> Option<String> {
    if order.is_empty() {
        return None;
    }
    let n = order.len();
    let at = current.and_then(|c| order.iter().position(|id| id == c));
    let next = match (at, forward) {
        (None, true) => 0,
        (None, false) => n - 1,
        (Some(i), true) => (i + 1) % n,
        (Some(i), false) => (i + n - 1) % n,
    };
    Some(order[next].clone())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Heading {
    Left,
    Right,
    Up,
    Down,
}

/// The nearest node in an arrow-key direction: inside a 45° cone either
/// side of the heading, scored by distance with a penalty for drifting off
/// axis.
pub fn nearest_in_heading(
    nodes: &[(String, (f32, f32))],
    current: &str,
    heading: Heading,
) -> Option<String> {
    let from = nodes.iter().find(|(id, _)| id == current)?.1;
    let axis = match heading {
        Heading::Left => (-1.0, 0.0),
        Heading::Right => (1.0, 0.0),
        Heading::Up => (0.0, -1.0),
        Heading::Down => (0.0, 1.0),
    };
    nodes
        .iter()
        .filter(|(id, _)| id != current)
        .filter_map(|(id, p)| {
            let d = (p.0 - from.0, p.1 - from.1);
            let along = d.0 * axis.0 + d.1 * axis.1;
            let across = (d.0 * axis.1 - d.1 * axis.0).abs();
            (along > 0.0 && across <= along).then_some((id, along + across * 2.0))
        })
        .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(b.0)))
        .map(|(id, _)| id.clone())
}

/// Why a statement may not run. Every statement the Studio executes is
/// SELECT-only under the engine's reading unless it comes from a reviewed
/// write plan (spec §13, G25).
pub fn gate_statement(db: DatabaseType, sql: &str, approved_write: bool) -> Result<(), String> {
    if approved_write {
        return Ok(());
    }
    let verdict = sqlly_intel::query::safety::classify_select_only_for(db, sql);
    if verdict.select_only {
        Ok(())
    } else {
        Err(verdict
            .reason
            .unwrap_or_else(|| "not a read-only statement".to_string()))
    }
}

/// What an in-flight request is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Purpose {
    Search,
    /// A bounded sample of one node type (explorer click).
    Sample,
    Expand,
    Path,
}

/// One running request: its scene ticket, its cancel handle (`C`, a
/// `QueryCancel` in the app) and when it started.
pub struct InFlight<C> {
    pub ticket: RequestTicket,
    pub purpose: Purpose,
    pub cancel: Option<C>,
    pub started: Instant,
}

/// The requests the Studio is waiting on, keyed by expansion. A result is
/// only accepted when [`Requests::finish`] still knows its ticket; cancel,
/// rescope and close drop entries, so their late results find nothing and
/// are discarded (G10, G11).
pub struct Requests<C> {
    map: BTreeMap<ExpansionId, InFlight<C>>,
}

impl<C> Default for Requests<C> {
    fn default() -> Self {
        Self {
            map: BTreeMap::new(),
        }
    }
}

impl<C> Requests<C> {
    pub fn insert(&mut self, ticket: RequestTicket, purpose: Purpose) {
        self.map.insert(
            ticket.expansion,
            InFlight {
                ticket,
                purpose,
                cancel: None,
                started: Instant::now(),
            },
        );
    }

    pub fn set_cancel(&mut self, expansion: ExpansionId, cancel: C) {
        if let Some(f) = self.map.get_mut(&expansion) {
            f.cancel = Some(cancel);
        }
    }

    /// Whether `ticket` is still the live request for its expansion.
    pub fn is_live(&self, ticket: &RequestTicket) -> bool {
        self.map
            .get(&ticket.expansion)
            .is_some_and(|f| &f.ticket == ticket)
    }

    /// Take the request a result belongs to; `None` means the result is
    /// stale and must be dropped.
    pub fn finish(&mut self, ticket: &RequestTicket) -> Option<InFlight<C>> {
        if !self.is_live(ticket) {
            return None;
        }
        self.map.remove(&ticket.expansion)
    }

    pub fn cancel(&mut self, expansion: ExpansionId) -> Option<InFlight<C>> {
        self.map.remove(&expansion)
    }

    /// Drop everything (database switch, close).
    pub fn drain(&mut self) -> Vec<InFlight<C>> {
        std::mem::take(&mut self.map).into_values().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn ids(&self) -> Vec<ExpansionId> {
        self.map.keys().copied().collect()
    }
}

/// Hues (degrees) of the categorical node palette, one per
/// `perspective::PALETTE_SIZE` slot, spaced so neighbouring slots differ
/// clearly. Lightness is picked per theme by the painter.
pub const PALETTE_HUES: [f32; 12] = [
    212.0, 28.0, 145.0, 340.0, 265.0, 52.0, 185.0, 5.0, 95.0, 300.0, 235.0, 160.0,
];

/// `#rrggbb` → (r, g, b) in 0..1.
pub fn parse_hex_color(s: &str) -> Option<(f32, f32, f32)> {
    let hex = s.strip_prefix('#')?;
    if hex.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(hex, 16).ok()?;
    Some((
        ((v >> 16) & 0xff) as f32 / 255.0,
        ((v >> 8) & 0xff) as f32 / 255.0,
        (v & 0xff) as f32 / 255.0,
    ))
}

/// The deterministic layout seed: `SQLLY_GRAPH_LAYOUT_SEED` when it parses,
/// else 7 (the contract default).
pub fn layout_seed(env: Option<&str>) -> u64 {
    env.and_then(|s| s.trim().parse().ok()).unwrap_or(7)
}

/// Ease-out cubic for layout animation, `t` in 0..=1.
pub fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

pub fn lerp(a: (f32, f32), b: (f32, f32), t: f32) -> (f32, f32) {
    (a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
}

/// Where a newly arrived node starts before the layout settles: next to
/// the node it was expanded from, fanned out by its index, so expansion
/// grows from the parent instead of jumping in from the origin.
pub fn spawn_position(anchor: Option<(f32, f32)>, index: usize, count: usize) -> (f32, f32) {
    let anchor = anchor.unwrap_or((0.0, 0.0));
    let count = count.max(1) as f32;
    let a = index as f32 / count * std::f32::consts::TAU;
    let r = NODE_RADIUS * 5.0 + (count.sqrt() * NODE_RADIUS);
    (anchor.0 + r * a.cos(), anchor.1 + r * a.sin())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::graph::studio::identity::SourceScope;

    fn close(a: (f32, f32), b: (f32, f32)) -> bool {
        (a.0 - b.0).abs() < 1e-3 && (a.1 - b.1).abs() < 1e-3
    }

    #[test]
    fn screen_and_world_round_trip_under_any_camera() {
        let cam = Camera {
            pan: (37.5, -12.0),
            zoom: 2.25,
        };
        for p in [(0.0, 0.0), (100.0, -40.0), (-3.5, 9.25)] {
            assert!(close(cam.to_world(cam.to_screen(p)), p));
        }
    }

    #[test]
    fn zoom_about_cursor_keeps_the_point_under_the_cursor() {
        // G29: cursor-relative zoom, at any pan and on high-DPI (the camera
        // works in logical px, so the scale factor never enters).
        let mut cam = Camera {
            pan: (120.0, 80.0),
            zoom: 0.8,
        };
        let cursor = (333.0, 211.0);
        let under = cam.to_world(cursor);
        cam.zoom_about(2.0, cursor);
        assert!(close(cam.to_screen(under), cursor));
        cam.zoom_about(0.3, cursor);
        assert!(close(cam.to_screen(under), cursor));
    }

    #[test]
    fn zoom_is_clamped() {
        let mut cam = Camera::default();
        cam.zoom_about(100.0, (0.0, 0.0));
        assert_eq!(cam.zoom, MAX_ZOOM);
        cam.zoom_about(0.0, (0.0, 0.0));
        assert_eq!(cam.zoom, MIN_ZOOM);
        assert_eq!(clamp_zoom(f32::NAN), 1.0);
    }

    #[test]
    fn fit_centres_the_content() {
        let rect = WorldRect::around([(0.0, 0.0), (200.0, 100.0)], 0.0).unwrap();
        let cam = Camera::fit(rect, (800.0, 600.0), 40.0);
        let c = cam.to_screen((100.0, 50.0));
        assert!(close(c, (400.0, 300.0)));
        // Every corner lands inside the view.
        for p in [(0.0, 0.0), (200.0, 100.0)] {
            let s = cam.to_screen(p);
            assert!(s.0 >= 0.0 && s.0 <= 800.0 && s.1 >= 0.0 && s.1 <= 600.0);
        }
    }

    #[test]
    fn hit_testing_follows_pan_and_zoom() {
        let nodes = vec![
            HitNode {
                position: (0.0, 0.0),
                radius: NODE_RADIUS,
            },
            HitNode {
                position: (100.0, 0.0),
                radius: NODE_RADIUS,
            },
        ];
        let cam = Camera {
            pan: (50.0, 50.0),
            zoom: 2.0,
        };
        // Node 1's centre is at screen (250, 50).
        assert_eq!(hit_node(&nodes, &cam, (250.0, 50.0)), Some(1));
        assert_eq!(hit_node(&nodes, &cam, (250.0 + 35.0, 50.0)), Some(1));
        assert_eq!(hit_node(&nodes, &cam, (250.0 + 37.0, 50.0)), None);
        assert_eq!(hit_node(&nodes, &cam, (50.0, 50.0)), Some(0));
    }

    #[test]
    fn tiny_zoom_keeps_a_minimum_hit_area() {
        let nodes = vec![HitNode {
            position: (0.0, 0.0),
            radius: NODE_RADIUS,
        }];
        let cam = Camera {
            pan: (0.0, 0.0),
            zoom: 0.1,
        };
        // Drawn radius is 1.8 px, but the pointer still gets 9 px.
        assert_eq!(hit_node(&nodes, &cam, (8.0, 0.0)), Some(0));
    }

    #[test]
    fn topmost_node_wins_an_overlap() {
        let nodes = vec![
            HitNode {
                position: (0.0, 0.0),
                radius: 20.0,
            },
            HitNode {
                position: (10.0, 0.0),
                radius: 20.0,
            },
        ];
        assert_eq!(hit_node(&nodes, &Camera::default(), (5.0, 0.0)), Some(1));
    }

    #[test]
    fn parallel_edges_get_distinct_selectable_curves() {
        // G07: three edges between the same two nodes.
        let a = (0.0, 0.0);
        let b = (200.0, 0.0);
        let geoms: Vec<EdgeGeom> = (0..3)
            .map(|i| edge_geometry(a, b, (i, 3), false, (NODE_RADIUS, NODE_RADIUS)))
            .collect();
        assert!(matches!(geoms[1], EdgeGeom::Straight { .. }));
        assert!(matches!(geoms[0], EdgeGeom::Curve { .. }));
        let cam = Camera::default();
        for (i, g) in geoms.iter().enumerate() {
            let mid = g.midpoint();
            assert_eq!(hit_edge(&geoms, &cam, mid), Some(i), "edge {i}");
        }
        // The middle edge ends at the target's rim, not its centre.
        if let EdgeGeom::Straight { end, .. } = geoms[1] {
            assert!(close(end, (200.0 - NODE_RADIUS, 0.0)));
        }
    }

    #[test]
    fn opposite_directions_bend_apart() {
        let a = (0.0, 0.0);
        let b = (100.0, 0.0);
        let r = (NODE_RADIUS, NODE_RADIUS);
        let forward = edge_geometry(a, b, (0, 2), false, r);
        let back = edge_geometry(b, a, (1, 2), true, r);
        assert!((forward.midpoint().1 - back.midpoint().1).abs() > 10.0);
    }

    #[test]
    fn self_loops_are_loops_and_stack() {
        let p = (10.0, 10.0);
        let first = edge_geometry(p, p, (0, 2), false, (NODE_RADIUS, NODE_RADIUS));
        let second = edge_geometry(p, p, (1, 2), false, (NODE_RADIUS, NODE_RADIUS));
        let (EdgeGeom::Loop { radius: r0, .. }, EdgeGeom::Loop { radius: r1, .. }) =
            (first, second)
        else {
            panic!("self edges must be loops");
        };
        assert!(r1 > r0);
        assert!(first.arrow().is_none());
        let cam = Camera::default();
        assert_eq!(hit_edge(&[first], &cam, first.midpoint()), Some(0));
    }

    #[test]
    fn a_click_on_the_label_text_picks_its_edge() {
        let label = LabelBox::new((100.0, 100.0), "bill_to_address", 12.0);
        assert_eq!(hit_label(&[label], (100.0, 100.0)), Some(0));
        // The end of the text, well off a vertical edge line.
        assert_eq!(
            hit_label(&[label], (100.0 + label.half.0 - 2.0, 104.0)),
            Some(0)
        );
        assert_eq!(
            hit_label(&[label], (100.0, 100.0 + label.half.1 + 1.0)),
            None
        );
        let over = LabelBox::new((104.0, 100.0), "ship_to_address", 12.0);
        assert_eq!(hit_label(&[label, over], (104.0, 100.0)), Some(1));
    }

    #[test]
    fn arrow_points_at_the_target() {
        let g = edge_geometry((0.0, 0.0), (100.0, 0.0), (0, 1), false, (10.0, 10.0));
        let (tip, dir) = g.arrow().unwrap();
        assert!(close(tip, (90.0, 0.0)));
        assert!(close(dir, (1.0, 0.0)));
    }

    #[test]
    fn rubber_band_selects_centres_inside_it() {
        let nodes: Vec<HitNode> = [(0.0, 0.0), (50.0, 50.0), (300.0, 300.0)]
            .into_iter()
            .map(|p| HitNode {
                position: p,
                radius: NODE_RADIUS,
            })
            .collect();
        let cam = Camera {
            pan: (10.0, 10.0),
            zoom: 1.0,
        };
        // Dragged bottom-right to top-left: still normalized.
        assert_eq!(
            nodes_in_band(&nodes, &cam, (100.0, 100.0), (0.0, 0.0)),
            vec![0, 1]
        );
    }

    #[test]
    fn labels_truncate_on_char_boundaries() {
        assert_eq!(truncate_label("Customer", 24), ("Customer".into(), false));
        let (cut, was) = truncate_label("Zürich Gesellschaft für Ökologie", 10);
        assert!(was);
        assert_eq!(cut.chars().count(), 10);
        assert!(cut.ends_with('…'));
        assert_eq!(truncate_label("a\nb", 5).0, "a b");
        assert!(!shows_label(0.3, false));
        assert!(shows_label(0.3, true));
    }

    fn pts(v: &[(&str, (f32, f32))]) -> Vec<(String, (f32, f32))> {
        v.iter().map(|(id, p)| (id.to_string(), *p)).collect()
    }

    #[test]
    fn tab_order_reads_rows_then_columns_and_wraps() {
        let nodes = pts(&[("c", (10.0, 200.0)), ("b", (300.0, 5.0)), ("a", (0.0, 0.0))]);
        let order = reading_order(&nodes);
        assert_eq!(order, vec!["a", "b", "c"]);
        assert_eq!(step_in_order(&order, None, true).as_deref(), Some("a"));
        assert_eq!(step_in_order(&order, None, false).as_deref(), Some("c"));
        assert_eq!(step_in_order(&order, Some("c"), true).as_deref(), Some("a"));
        assert_eq!(
            step_in_order(&order, Some("a"), false).as_deref(),
            Some("c")
        );
        assert_eq!(step_in_order(&[], None, true), None);
    }

    #[test]
    fn arrows_move_to_the_nearest_node_in_that_direction() {
        let nodes = pts(&[
            ("mid", (0.0, 0.0)),
            ("right", (100.0, 10.0)),
            ("far_right", (300.0, 0.0)),
            ("up", (5.0, -80.0)),
            ("diagonal", (100.0, 150.0)),
        ]);
        assert_eq!(
            nearest_in_heading(&nodes, "mid", Heading::Right).as_deref(),
            Some("right")
        );
        assert_eq!(
            nearest_in_heading(&nodes, "mid", Heading::Up).as_deref(),
            Some("up")
        );
        // Nothing to the left.
        assert_eq!(nearest_in_heading(&nodes, "mid", Heading::Left), None);
        // Down: the diagonal node is outside the 45° cone of nothing else,
        // so it is the only candidate.
        assert_eq!(
            nearest_in_heading(&nodes, "mid", Heading::Down).as_deref(),
            Some("diagonal")
        );
    }

    #[test]
    fn read_only_gate_refuses_writes_and_allows_reads() {
        assert!(gate_statement(DatabaseType::SqlServer, "SELECT 1", false).is_ok());
        assert!(
            gate_statement(
                DatabaseType::Postgres,
                "SELECT n.* FROM \"t\" n WHERE n.\"id\" = 1",
                false
            )
            .is_ok()
        );
        let refused = gate_statement(DatabaseType::SqlServer, "DELETE FROM dbo.Customer", false);
        assert!(refused.is_err());
        assert!(
            gate_statement(
                DatabaseType::Postgres,
                "SELECT 1; DROP TABLE customer",
                false
            )
            .is_err()
        );
        // A reviewed write plan is the only way through.
        assert!(gate_statement(DatabaseType::SqlServer, "DELETE FROM dbo.Customer", true).is_ok());
    }

    fn ticket(expansion: u64, epoch: u64, db: &str) -> RequestTicket {
        RequestTicket {
            expansion,
            epoch,
            scope: SourceScope::new("c", db),
        }
    }

    #[test]
    fn stale_and_cancelled_tickets_are_rejected() {
        let mut r: Requests<()> = Requests::default();
        r.insert(ticket(1, 0, "Sales"), Purpose::Expand);
        r.insert(ticket(2, 0, "Sales"), Purpose::Search);
        // Same expansion id but another epoch (a rescope happened): stale.
        assert!(r.finish(&ticket(1, 1, "Sales")).is_none());
        // Another database: stale.
        assert!(r.finish(&ticket(1, 0, "Other")).is_none());
        assert!(r.finish(&ticket(1, 0, "Sales")).is_some());
        // Finished once; a duplicate delivery is dropped.
        assert!(r.finish(&ticket(1, 0, "Sales")).is_none());
        // Cancelled: the late result finds nothing.
        assert!(r.cancel(2).is_some());
        assert!(r.finish(&ticket(2, 0, "Sales")).is_none());
        assert!(r.is_empty());
    }

    #[test]
    fn rescope_drops_every_request_and_the_scene_rejects_old_tickets() {
        use sqlly_intel::graph::studio::scene::{ExpansionKind, GraphDelta, Scene, SceneError};
        let mut scene = Scene::new(SourceScope::new("c", "Sales"));
        let mut r: Requests<()> = Requests::default();
        let t = scene.begin(ExpansionKind::Expand, "x", vec![]);
        r.insert(t.clone(), Purpose::Expand);
        // Database switch mid-query (G11).
        scene.rescope(SourceScope::new("c", "Archive"));
        assert_eq!(r.drain().len(), 1);
        assert!(r.finish(&t).is_none());
        assert_eq!(
            scene.apply(&t, GraphDelta::default(), false),
            Err(SceneError::WrongScope)
        );
    }

    #[test]
    fn one_hue_per_palette_slot() {
        assert_eq!(
            PALETTE_HUES.len(),
            sqlly_intel::graph::studio::perspective::PALETTE_SIZE
        );
    }

    #[test]
    fn hex_colors_parse() {
        assert_eq!(parse_hex_color("#ff0000"), Some((1.0, 0.0, 0.0)));
        assert_eq!(parse_hex_color("ff0000"), None);
        assert_eq!(parse_hex_color("#ff00"), None);
    }

    #[test]
    fn layout_seed_reads_the_env_value() {
        assert_eq!(layout_seed(Some("42")), 42);
        assert_eq!(layout_seed(Some(" 9 ")), 9);
        assert_eq!(layout_seed(Some("x")), 7);
        assert_eq!(layout_seed(None), 7);
    }

    #[test]
    fn spawn_positions_fan_out_around_the_parent() {
        let a = spawn_position(Some((100.0, 100.0)), 0, 4);
        let b = spawn_position(Some((100.0, 100.0)), 2, 4);
        assert!(close(
            ((a.0 + b.0) / 2.0, (a.1 + b.1) / 2.0),
            (100.0, 100.0)
        ));
        assert!(ease(0.0).abs() < 1e-6 && (ease(1.0) - 1.0).abs() < 1e-6);
        assert!(close(lerp((0.0, 0.0), (10.0, 20.0), 0.5), (5.0, 10.0)));
    }
}
