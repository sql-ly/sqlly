//! Orthogonal edge routing: obstacle-avoiding A* over a candidate-line lattice,
//! manual waypoint passthrough, parallel-edge offsets and self-loop shapes.
//!
//! `route` is deterministic: candidate lines are sorted deduplicated vectors,
//! the open set is a min-heap popped in a total order (cost, turns, position,
//! direction), and every tie-break falls back to geometry then insertion order.
//! The search is bounded by `RouteOptions::max_expansions`; when it gives up
//! (or the direct elbow is unobstructed) the result is the simple elbow path,
//! so routing always returns a polyline.

use std::cell::RefCell;

use crate::fixed::{Fixed, Point, Rect, UNITS_PER_PIXEL};

/// Turn penalty in raw units (1/2 logical pixel) so shorter paths with fewer
/// bends win ties.
const TURN_PENALTY_RAW: i64 = 8;

/// Maximum obstacle count considered per route call; the rest (farthest from
/// the corridor center) are ignored. Callers should pre-prune through
/// `SpatialIndex::card_obstacles`, which keeps this cap rarely binding.
const OBSTACLE_CAP: usize = 64;

/// Search-corridor slack in raw units added around the endpoint stubs so paths
/// can round the ends of nearby obstacles.
const CORRIDOR_SLACK_RAW: i64 = 512;

/// Direction an edge leaves or enters a card: the outward normal of the card
/// side the port sits on.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Side {
    /// Outward to the left.
    Left,
    /// Outward to the right.
    Right,
    /// Outward through the top (y decreases).
    Top,
    /// Outward through the bottom (y increases).
    Bottom,
}

impl Side {
    /// Outward unit vector in raw units (screen coordinates, y down).
    pub const fn unit(self) -> (i64, i64) {
        match self {
            Side::Left => (-1, 0),
            Side::Right => (1, 0),
            Side::Top => (0, -1),
            Side::Bottom => (0, 1),
        }
    }

    fn is_horizontal(self) -> bool {
        matches!(self, Side::Left | Side::Right)
    }
}

/// An attachment point for an edge: a position plus the card side it faces.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Port {
    /// World position of the port.
    pub position: Point,
    /// Outward normal of the card at the port.
    pub side: Side,
}

/// Tunables for [`route`].
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct RouteOptions {
    /// Length of the initial/final escape segment out of a port. Always at
    /// least `clearance + 1/16 px` internally so the lattice starts outside the
    /// inflated port card.
    pub stub: Fixed,
    /// Distance kept from obstacle edges.
    pub clearance: Fixed,
    /// Upper bound on A* expansions before falling back to the elbow.
    pub max_expansions: u32,
}

impl Default for RouteOptions {
    fn default() -> Self {
        RouteOptions {
            stub: Fixed::from_raw(16 * UNITS_PER_PIXEL),
            clearance: Fixed::from_raw(4 * UNITS_PER_PIXEL),
            max_expansions: 20_000,
        }
    }
}

/// Routes one orthogonal edge from `start` to `end` through the (possibly
/// empty) user-pinned `manual_waypoints`, avoiding `obstacles` (card bounds;
/// pass `SpatialIndex::card_obstacles` results). Returns the polyline including
/// both endpoints. Waypoints are passed through exactly; each leg between them
/// is routed independently.
///
/// When the search finds no corridor within the expansion budget the leg
/// degrades to the unobstructed elbow shape, which is also the fast path for
/// empty or far obstacle sets.
pub fn route(
    start: Port,
    end: Port,
    manual_waypoints: &[Point],
    obstacles: &[Rect],
    options: &RouteOptions,
) -> Vec<Point> {
    if manual_waypoints.is_empty() {
        if start.position == end.position {
            return vec![start.position];
        }
        return merge_collinear(route_leg(
            start.position,
            end.position,
            Some(start.side),
            Some(end.side),
            obstacles,
            options,
        ));
    }

    let mut stops: Vec<Point> = Vec::with_capacity(manual_waypoints.len() + 2);
    stops.push(start.position);
    for w in manual_waypoints {
        if *w != stops[stops.len() - 1] {
            stops.push(*w);
        }
    }
    if end.position != stops[stops.len() - 1] {
        stops.push(end.position);
    }
    if stops.len() == 1 {
        return stops;
    }

    let mut out: Vec<Point> = vec![stops[0]];
    for i in 0..stops.len() - 1 {
        let side_a = if i == 0 { Some(start.side) } else { None };
        let side_b = if i == stops.len() - 2 {
            Some(end.side)
        } else {
            None
        };
        let leg = route_leg(stops[i], stops[i + 1], side_a, side_b, obstacles, options);
        out.extend(leg.into_iter().skip(1));
    }
    merge_collinear(out)
}

/// A self-loop polyline for a card: a fixed-shape loop leaving and re-entering
/// the top edge, clamped strictly within `[card.min_x(), card.max_x()]`. The
/// first and last points are the two port positions.
///
/// Equivalent to [`self_loop_with_lane`]`(card, 0)`.
pub fn self_loop(card: Rect) -> Vec<Point> {
    self_loop_with_lane(card, 0)
}

/// A lane-aware self-loop polyline for a card so multiple self-loops on the
/// same entity stack as concentric arches without overlapping.
///
/// Both attachment points lie on `card.min_y()` (strictly within
/// `[card.min_y(), card.max_y()]`) and their x-coordinates are clamped to
/// `[card.min_x(), card.max_x()]`, even for narrow cards (`width < 48px`).
pub fn self_loop_with_lane(card: Rect, lane: usize) -> Vec<Point> {
    const MIN_LOOP_W_RAW: i64 = 24 * UNITS_PER_PIXEL;
    const MIN_LOOP_H_RAW: i64 = 16 * UNITS_PER_PIXEL;
    const LANE_STEP_X_RAW: i64 = 8 * UNITS_PER_PIXEL;
    const LANE_STEP_H_RAW: i64 = 12 * UNITS_PER_PIXEL;

    let card_w = card.width().raw().max(0);
    let card_h = card.height().raw().max(0);
    let lane_i = lane as i64;
    let base_w = (card_w / 4).max(MIN_LOOP_W_RAW.min(card_w / 2));
    let half_w = (base_w / 2).saturating_add(lane_i.saturating_mul(LANE_STEP_X_RAW));
    let h = (card_h / 5)
        .max(MIN_LOOP_H_RAW)
        .saturating_add(lane_i.saturating_mul(LANE_STEP_H_RAW));

    let min_x = card.min_x().raw();
    let max_x = card.max_x().raw();
    let cx = card.center().x.raw();
    let top = card.min_y().raw();
    let x0 = cx.saturating_sub(half_w).clamp(min_x, max_x);
    let x1 = cx.saturating_add(half_w).clamp(min_x, max_x);
    let loop_top = top.saturating_sub(h);
    vec![
        Point::new(Fixed::from_raw(x0), Fixed::from_raw(top)),
        Point::new(Fixed::from_raw(x0), Fixed::from_raw(loop_top)),
        Point::new(Fixed::from_raw(x1), Fixed::from_raw(loop_top)),
        Point::new(Fixed::from_raw(x1), Fixed::from_raw(top)),
    ]
}

/// Lanes a bundle of parallel edges between the same ports: `index` of `total`
/// offsets the path perpendicular to its middle segment using symmetric lane
/// offsets centered at zero (for `total = 2`, `-spacing/2` and `+spacing/2`;
/// for `total = 3`, `-spacing`, `0`, and `+spacing`), keeping both endpoints
/// pinned to their ports.
///
/// - 2-point straight edges `[a, b]` expand into a 4-point orthogonal detour
///   offset perpendicular to the segment.
/// - 3-point L/V corner paths `[a, b, c]` expand into a 5-point orthogonal
///   path that preserves both the exit direction at `a` and the entry
///   direction at `c`.
/// - Paths with 4 or more points shift their middle segment perpendicular to
///   its travel direction (rotated 90° counter-clockwise).
///
/// Paths shorter than two points, degenerate zero-length edges, and
/// `total <= 1` return the path unchanged.
pub fn parallel_edge(path: &[Point], index: usize, total: usize, spacing: Fixed) -> Vec<Point> {
    if total <= 1 || index >= total || path.len() < 2 {
        return path.to_vec();
    }
    let twice_lane: i128 = 2 * (index as i128) - (total as i128 - 1);
    let offset =
        ((twice_lane * spacing.raw() as i128) / 2).clamp(i64::MIN as i128, i64::MAX as i128) as i64;
    if offset == 0 {
        return path.to_vec();
    }

    // 2-point straight segment: introduce a 4-point orthogonal detour offset
    // perpendicular to the segment.
    if path.len() == 2 {
        return parallel_straight_segment(path[0], path[1], offset);
    }

    // 3-point V/L corner path: preserve the exit direction at `a` and the
    // entry direction at `c` by shifting the corner along the first leg's axis
    // and stepping cleanly back to `c`'s entry axis.
    if path.len() == 3 {
        let (a, b, c) = (path[0], path[1], path[2]);
        let off = Fixed::from_raw(offset);
        if a.y == b.y && b.x == c.x && a.x != b.x && b.y != c.y {
            // Horizontal exit from `a`, vertical entry into `c`.
            let p1_x = clamp_past_origin(a.x, b.x, b.x + off);
            let turn_y = split_entry_axis(b.y, c.y, off.abs());
            return merge_collinear(vec![
                a,
                Point::new(p1_x, a.y),
                Point::new(p1_x, turn_y),
                Point::new(c.x, turn_y),
                c,
            ]);
        }
        if a.x == b.x && b.y == c.y && a.y != b.y && b.x != c.x {
            // Vertical exit from `a`, horizontal entry into `c`.
            let p1_y = clamp_past_origin(a.y, b.y, b.y + off);
            let turn_x = split_entry_axis(b.x, c.x, off.abs());
            return merge_collinear(vec![
                a,
                Point::new(a.x, p1_y),
                Point::new(turn_x, p1_y),
                Point::new(turn_x, c.y),
                c,
            ]);
        }
        // Collinear or degenerate 3-point path: offset as a straight segment.
        return parallel_straight_segment(a, c, offset);
    }

    let m = (path.len() - 2) / 2;
    let (dx, dy) = axis_unit(path[m], path[m + 1]);
    // Rotate 90° counter-clockwise: (x, y) -> (-y, x).
    let (nx, ny) = (-dy, dx);
    path.iter()
        .enumerate()
        .map(|(i, p)| {
            if i == m || i == m + 1 {
                p.translate(
                    Fixed::from_raw(nx.saturating_mul(offset)),
                    Fixed::from_raw(ny.saturating_mul(offset)),
                )
            } else {
                *p
            }
        })
        .collect()
}

/// 4-point orthogonal detour for a straight segment `[a, b]`, offset
/// perpendicular to the segment by `offset` raw units (90° CCW).
fn parallel_straight_segment(a: Point, b: Point, offset: i64) -> Vec<Point> {
    if a == b {
        return vec![a, b];
    }
    let (dx, dy) = axis_unit(a, b);
    let (nx, ny) = (-dy, dx);
    let sx = Fixed::from_raw(nx.saturating_mul(offset));
    let sy = Fixed::from_raw(ny.saturating_mul(offset));
    vec![a, a.translate(sx, sy), b.translate(sx, sy), b]
}

/// Clamps `candidate` so it stays strictly on the `corner` side of `origin`,
/// preserving the exit direction along the first segment.
fn clamp_past_origin(origin: Fixed, corner: Fixed, candidate: Fixed) -> Fixed {
    if corner > origin {
        let min_step = Fixed::ONE
            .min((corner - origin) / 2)
            .max(Fixed::from_raw(1));
        candidate.max(origin + min_step)
    } else {
        let min_step = Fixed::ONE
            .min((origin - corner) / 2)
            .max(Fixed::from_raw(1));
        candidate.min(origin - min_step)
    }
}

/// Picks a turn coordinate strictly between `corner` and `end`, shifted away
/// from `corner` by `mag` so nested lanes neither cross nor overlap.
fn split_entry_axis(corner: Fixed, end: Fixed, mag: Fixed) -> Fixed {
    let diff = end.raw().saturating_sub(corner.raw());
    let mid = corner.raw().saturating_add(diff / 2);
    let dir = if diff >= 0 { 1i64 } else { -1i64 };
    let lo = corner.min(end).raw().saturating_add(1);
    let hi = corner.max(end).raw().saturating_sub(1);
    if lo > hi {
        return corner;
    }
    Fixed::from_raw(
        mid.saturating_add(dir.saturating_mul(mag.raw()))
            .clamp(lo, hi),
    )
}

/// Fixed-capacity stack buffer for candidate elbow polylines (at most 6 points).
#[derive(Clone, Copy)]
struct StackPath {
    pts: [Point; 6],
    len: usize,
}

impl StackPath {
    const EMPTY: Self = StackPath {
        pts: [Point::ORIGIN; 6],
        len: 0,
    };

    fn from_slice(slice: &[Point]) -> Self {
        let mut pts = [Point::ORIGIN; 6];
        pts[..slice.len()].copy_from_slice(slice);
        StackPath {
            pts,
            len: slice.len(),
        }
    }

    fn as_slice(&self) -> &[Point] {
        &self.pts[..self.len]
    }

    fn to_vec(self) -> Vec<Point> {
        self.pts[..self.len].to_vec()
    }
}

/// Routes one leg between two stops. `side_a`/`side_b` are the port sides for
/// the first/last legs of a full route and `None` for legs between manual
/// waypoints.
fn route_leg(
    a: Point,
    b: Point,
    side_a: Option<Side>,
    side_b: Option<Side>,
    obstacles: &[Rect],
    options: &RouteOptions,
) -> Vec<Point> {
    // Straight or L-shaped paths when nothing is in the way.
    let (candidates, count) = elbow_candidates(a, b, side_a, side_b, options.stub);
    for candidate in &candidates[..count] {
        if !path_blocked(candidate.as_slice(), a, b, obstacles) {
            return candidate.to_vec();
        }
    }
    astar_leg(a, b, side_a, side_b, obstacles, options).unwrap_or_else(|| candidates[0].to_vec())
}

/// Deterministic elbow shapes, best candidate first. The first entry is the
/// fallback of last resort, so `count >= 1` always holds.
fn elbow_candidates(
    a: Point,
    b: Point,
    side_a: Option<Side>,
    side_b: Option<Side>,
    stub: Fixed,
) -> ([StackPath; 3], usize) {
    let mut out = [StackPath::EMPTY; 3];
    let mut count = 0usize;
    match (side_a, side_b) {
        (Some(sa), Some(sb)) => {
            let u1 = sa.unit();
            let u2 = sb.unit();
            let s = Point::new(
                a.x + Fixed::from_raw(u1.0.saturating_mul(stub.raw())),
                a.y + Fixed::from_raw(u1.1.saturating_mul(stub.raw())),
            );
            let e = Point::new(
                b.x + Fixed::from_raw(u2.0.saturating_mul(stub.raw())),
                b.y + Fixed::from_raw(u2.1.saturating_mul(stub.raw())),
            );
            if sa.is_horizontal() == sb.is_horizontal() {
                // Both horizontal or both vertical: Z shape through the stub midline.
                let mid = midpoint(s, e, sa.is_horizontal());
                out[0] = StackPath::from_slice(&[a, s, mid.0, mid.1, e, b]);
            } else {
                // Perpendicular sides: single corner on the stub lines.
                let corner = if sa.is_horizontal() {
                    Point::new(e.x, s.y)
                } else {
                    Point::new(s.x, e.y)
                };
                out[0] = StackPath::from_slice(&[a, s, corner, e, b]);
            }
            count = 1;
        }
        _ => {
            if a.x == b.x || a.y == b.y {
                out[count] = StackPath::from_slice(&[a, b]);
                count += 1;
            }
            out[count] = StackPath::from_slice(&[a, Point::new(b.x, a.y), b]);
            count += 1;
            out[count] = StackPath::from_slice(&[a, Point::new(a.x, b.y), b]);
            count += 1;
        }
    }
    (out, count)
}

/// The two middle points of a Z-shaped elbow between `s` and `e`.
fn midpoint(s: Point, e: Point, horizontal: bool) -> (Point, Point) {
    if horizontal {
        let mx = Fixed::from_raw((s.x.raw() + e.x.raw()).div_euclid(2));
        (Point::new(mx, s.y), Point::new(mx, e.y))
    } else {
        let my = Fixed::from_raw((s.y.raw() + e.y.raw()).div_euclid(2));
        (Point::new(s.x, my), Point::new(e.x, my))
    }
}

/// Unit vector along the dominant axis from `a` to `b`.
fn axis_unit(a: Point, b: Point) -> (i64, i64) {
    let dx = (b.x - a.x).raw();
    let dy = (b.y - a.y).raw();
    if dx.abs() >= dy.abs() {
        (if dx >= 0 { 1 } else { -1 }, 0)
    } else {
        (0, if dy >= 0 { 1 } else { -1 })
    }
}

/// Checks the whole candidate path, exempting the first segment from obstacles
/// containing `a` and the last from obstacles containing `b` (the port's own
/// card sits on those segments by definition).
fn path_blocked(path: &[Point], a: Point, b: Point, obstacles: &[Rect]) -> bool {
    if obstacles.is_empty() {
        return false;
    }
    let last_seg = path.len() - 2;
    for i in 0..=last_seg {
        let exempt = if i == 0 {
            Some(a)
        } else if i == last_seg {
            Some(b)
        } else {
            None
        };
        if blocked_except_containing(path[i], path[i + 1], obstacles, exempt) {
            return true;
        }
    }
    false
}

/// Segment-blocked check with axis direction and `(min, max)` hoisted outside
/// the obstacle loop, optionally ignoring obstacles containing `exempt`.
fn blocked_except_containing(
    a: Point,
    b: Point,
    obstacles: &[Rect],
    exempt: Option<Point>,
) -> bool {
    if obstacles.is_empty() {
        return false;
    }
    if a.x == b.x {
        let x = a.x;
        let (y1, y2) = if a.y <= b.y { (a.y, b.y) } else { (b.y, a.y) };
        match exempt {
            Some(ex) => obstacles.iter().any(|o| {
                !o.contains_point(ex)
                    && o.min_x() < x
                    && o.max_x() > x
                    && y1 < o.max_y()
                    && y2 > o.min_y()
            }),
            None => obstacles
                .iter()
                .any(|o| o.min_x() < x && o.max_x() > x && y1 < o.max_y() && y2 > o.min_y()),
        }
    } else {
        let y = a.y;
        let (x1, x2) = if a.x <= b.x { (a.x, b.x) } else { (b.x, a.x) };
        match exempt {
            Some(ex) => obstacles.iter().any(|o| {
                !o.contains_point(ex)
                    && o.min_y() < y
                    && o.max_y() > y
                    && x1 < o.max_x()
                    && x2 > o.min_x()
            }),
            None => obstacles
                .iter()
                .any(|o| o.min_y() < y && o.max_y() > y && x1 < o.max_x() && x2 > o.min_x()),
        }
    }
}

/// Bitflags stored per lattice cell `(yi * w + xi)`.
const BIT_FORBIDDEN: u8 = 1 << 0;
const BIT_H_BLOCKED: u8 = 1 << 1;
const BIT_V_BLOCKED: u8 = 1 << 2;

/// High bit of `Slot::turns` marking a state as permanently closed after pop.
const CLOSED_BIT: u32 = 1 << 31;

/// Per-state best-cost record in the flat A* table (16 bytes; all 4 directions
/// of one lattice cell occupy a single 64-byte cache line).
#[derive(Clone, Copy, Default)]
struct Slot {
    g: i64,
    stamp: u32,
    turns: u32,
}

/// Compact 4-ary min-heap over `(f, tie)` pairs where `tie` packs
/// `(turns << 32) | packed_pos`, preserving the exact total order
/// `(f, turns, xi, yi, dir)` with half the tree height and 4 cache-aligned
/// children per 64-byte cache line.
struct MinHeap4 {
    data: Vec<(i64, u64)>,
}

impl MinHeap4 {
    fn new() -> Self {
        MinHeap4 { data: Vec::new() }
    }

    #[inline]
    fn clear(&mut self) {
        self.data.clear();
    }

    #[inline]
    fn push(&mut self, item: (i64, u64)) {
        let mut idx = self.data.len();
        self.data.push(item);
        while idx > 0 {
            let parent = (idx - 1) >> 2;
            let pval = self.data[parent];
            if item >= pval {
                break;
            }
            self.data[idx] = pval;
            idx = parent;
        }
        self.data[idx] = item;
    }

    #[inline]
    fn pop(&mut self) -> Option<(i64, u64)> {
        let top = *self.data.first()?;
        let last = self.data.pop()?;
        let len = self.data.len();
        if len > 0 {
            let mut idx = 0usize;
            loop {
                let c0 = (idx << 2) + 1;
                if c0 >= len {
                    break;
                }
                let (best_val, best) = if c0 + 4 <= len {
                    let v0 = self.data[c0];
                    let v1 = self.data[c0 + 1];
                    let v2 = self.data[c0 + 2];
                    let v3 = self.data[c0 + 3];
                    let (b01, i01) = if v1 < v0 { (v1, c0 + 1) } else { (v0, c0) };
                    let (b23, i23) = if v3 < v2 { (v3, c0 + 3) } else { (v2, c0 + 2) };
                    if b23 < b01 { (b23, i23) } else { (b01, i01) }
                } else {
                    let mut best = c0;
                    let mut best_val = self.data[c0];
                    let mut c = c0 + 1;
                    while c < len {
                        let v = self.data[c];
                        if v < best_val {
                            best_val = v;
                            best = c;
                        }
                        c += 1;
                    }
                    (best_val, best)
                };
                if last <= best_val {
                    break;
                }
                self.data[idx] = best_val;
                idx = best;
            }
            self.data[idx] = last;
        }
        Some(top)
    }
}

/// Reusable thread-local scratch buffers for [`astar_leg`]. Generation stamps
/// isolate every call so output is 100% deterministic with zero per-edge
/// allocations for the search tables.
struct AstarScratch {
    stamp: u32,
    xs: Vec<i64>,
    ys: Vec<i64>,
    inflated: Vec<Rect>,
    cell_flags: Vec<u8>,
    /// Always kept zeroed between calls; each obstacle contributes at most +-1
    /// per cell and `inflated.len() <= OBSTACLE_CAP (64)`, so `i8` never overflows.
    diff: Vec<[i8; 4]>,
    prev_row: Vec<[i8; 4]>,
    slots: Vec<Slot>,
    came_from: Vec<u32>,
    open: MinHeap4,
    lattice: Vec<(usize, usize)>,
}

impl AstarScratch {
    fn new() -> Self {
        AstarScratch {
            stamp: 0,
            xs: Vec::new(),
            ys: Vec::new(),
            inflated: Vec::new(),
            cell_flags: Vec::new(),
            diff: Vec::new(),
            prev_row: Vec::new(),
            slots: Vec::new(),
            came_from: Vec::new(),
            open: MinHeap4::new(),
            lattice: Vec::new(),
        }
    }

    fn next_stamp(&mut self, num_states: usize) -> u32 {
        self.stamp = self.stamp.wrapping_add(1);
        if self.stamp == 0 {
            for slot in &mut self.slots {
                slot.stamp = 0;
            }
            self.stamp = 1;
        }
        if self.slots.len() < num_states {
            self.slots.resize(num_states, Slot::default());
            self.came_from.resize(num_states, u32::MAX);
        }
        self.stamp
    }
}

thread_local! {
    static ASTAR_SCRATCH: RefCell<AstarScratch> = RefCell::new(AstarScratch::new());
}

/// Packs `(turns, xi, yi, dir)` into a single `u64` preserving lexicographical
/// order `(turns, xi, yi, dir)` for lattices up to `16_384 x 16_384`.
#[inline]
fn pack_tie(turns: u32, xi: usize, yi: usize, dir: u8) -> u64 {
    let pos = ((xi as u32) << 18) | ((yi as u32) << 4) | (dir as u32);
    ((turns as u64) << 32) | (pos as u64)
}

#[inline]
fn unpack_tie(tie: u64) -> (u32, usize, usize, u8) {
    let turns = (tie >> 32) as u32;
    let pos = tie as u32;
    (
        turns,
        (pos >> 18) as usize,
        ((pos >> 4) & 0x3FFF) as usize,
        (pos & 0xF) as u8,
    )
}

/// Precomputes `BIT_FORBIDDEN`, `BIT_H_BLOCKED`, and `BIT_V_BLOCKED` for every
/// cell of the `w x h` candidate lattice in a single O(K log K + W * H) pass
/// via 2D difference arrays + prefix sums.
///
/// Requires `diff` to be all-zero on entry (and leaves `diff` all-zero on exit),
/// and `inflated.len() <= OBSTACLE_CAP`.
fn precompute_lattice_flags(
    xs: &[i64],
    ys: &[i64],
    inflated: &[Rect],
    diff: &mut Vec<[i8; 4]>,
    prev_row: &mut Vec<[i8; 4]>,
    cell_flags: &mut Vec<u8>,
) {
    debug_assert!(inflated.len() <= OBSTACLE_CAP);
    let w = xs.len();
    let h = ys.len();
    let cells = w * h;
    cell_flags.resize(cells, 0);
    if inflated.is_empty() {
        cell_flags[..cells].fill(0);
        return;
    }

    let dw = w + 1;
    let total_diff = dw * (h + 1);
    if diff.len() < total_diff {
        diff.resize(total_diff, [0; 4]);
    }

    let mut any = false;
    for o in inflated {
        let x0 = xs
            .binary_search(&o.min_x().raw())
            .expect("coord came from the same set");
        let x1 = xs
            .binary_search(&o.max_x().raw())
            .expect("coord came from the same set");
        let y0 = ys
            .binary_search(&o.min_y().raw())
            .expect("coord came from the same set");
        let y1 = ys
            .binary_search(&o.max_y().raw())
            .expect("coord came from the same set");
        if x0 >= x1 || y0 >= y1 {
            continue;
        }
        any = true;
        // Lane 0: forbidden = [x0 + 1, x1) x [y0 + 1, y1)
        if x0 + 1 < x1 && y0 + 1 < y1 {
            diff[(y0 + 1) * dw + (x0 + 1)][0] += 1;
            diff[(y0 + 1) * dw + x1][0] -= 1;
            diff[y1 * dw + (x0 + 1)][0] -= 1;
            diff[y1 * dw + x1][0] += 1;
        }
        // Lane 1: h_blocked = [x0, x1) x [y0 + 1, y1)
        if y0 + 1 < y1 {
            diff[(y0 + 1) * dw + x0][1] += 1;
            diff[(y0 + 1) * dw + x1][1] -= 1;
            diff[y1 * dw + x0][1] -= 1;
            diff[y1 * dw + x1][1] += 1;
        }
        // Lane 2: v_blocked = [x0 + 1, x1) x [y0, y1)
        if x0 + 1 < x1 {
            diff[y0 * dw + (x0 + 1)][2] += 1;
            diff[y0 * dw + x1][2] -= 1;
            diff[y1 * dw + (x0 + 1)][2] -= 1;
            diff[y1 * dw + x1][2] += 1;
        }
    }

    if !any {
        cell_flags[..cells].fill(0);
        return;
    }

    prev_row.resize(w, [0; 4]);
    prev_row[..w].fill([0; 4]);

    let diff_slice = &mut diff[..total_diff];
    let prev = &mut prev_row[..w];
    let flags = &mut cell_flags[..cells];

    for yi in 0..h {
        let row_off = yi * dw;
        let out_off = yi * w;
        let mut r0: i8 = 0;
        let mut r1: i8 = 0;
        let mut r2: i8 = 0;
        for xi in 0..w {
            let d = diff_slice[row_off + xi];
            diff_slice[row_off + xi] = [0; 4];
            r0 += d[0];
            r1 += d[1];
            r2 += d[2];
            let p = &mut prev[xi];
            p[0] += r0;
            p[1] += r1;
            p[2] += r2;
            flags[out_off + xi] =
                u8::from(p[0] > 0) | (u8::from(p[1] > 0) << 1) | (u8::from(p[2] > 0) << 2);
        }
        diff_slice[row_off + w] = [0; 4];
    }
    diff_slice[h * dw..total_diff].fill([0; 4]);
}

/// A* over the lattice of candidate x/y lines through the obstacle edges. Nodes
/// are lattice intersections outside every inflated obstacle; moves are
/// axis-aligned neighbor hops whose segment does not cross an obstacle interior.
/// Returns `None` when the expansion budget is exhausted or no corridor exists.
fn astar_leg(
    a: Point,
    b: Point,
    side_a: Option<Side>,
    side_b: Option<Side>,
    obstacles: &[Rect],
    options: &RouteOptions,
) -> Option<Vec<Point>> {
    let clearance = options.clearance;
    let min_stub = clearance + Fixed::ONE;
    let stub = options.stub.max(min_stub);

    let (s1, e1) = match (side_a, side_b) {
        (Some(sa), Some(sb)) => (offset(a, sa.unit(), stub), offset(b, sb.unit(), stub)),
        (Some(sa), None) => (offset(a, sa.unit(), stub), b),
        (None, Some(sb)) => (a, offset(b, sb.unit(), stub)),
        (None, None) => (a, b),
    };
    // Stub segments must be walkable; if the port faces into something else,
    // fall back to the elbow.
    if blocked_except_containing(a, s1, obstacles, Some(a))
        || blocked_except_containing(e1, b, obstacles, Some(b))
    {
        return None;
    }

    let corridor = Rect::from_corners(s1, e1).inflate(Fixed::from_raw(
        stub.raw().saturating_add(CORRIDOR_SLACK_RAW),
    ));

    ASTAR_SCRATCH.with(|cell| {
        let mut scratch = cell.borrow_mut();
        let scratch = &mut *scratch;
        fill_relevant_obstacles(obstacles, corridor, clearance, &mut scratch.inflated);

        let cap = 2 + 2 * scratch.inflated.len();
        scratch.xs.clear();
        scratch.xs.reserve(cap);
        scratch.ys.clear();
        scratch.ys.reserve(cap);
        scratch.xs.push(s1.x.raw());
        scratch.xs.push(e1.x.raw());
        scratch.ys.push(s1.y.raw());
        scratch.ys.push(e1.y.raw());
        for o in &scratch.inflated {
            scratch.xs.push(o.min_x().raw());
            scratch.xs.push(o.max_x().raw());
            scratch.ys.push(o.min_y().raw());
            scratch.ys.push(o.max_y().raw());
        }
        scratch.xs.sort_unstable();
        scratch.xs.dedup();
        scratch.ys.sort_unstable();
        scratch.ys.dedup();

        let w = scratch.xs.len();
        let h = scratch.ys.len();
        debug_assert!(w <= 16_384 && h <= 16_384);

        precompute_lattice_flags(
            &scratch.xs,
            &scratch.ys,
            &scratch.inflated,
            &mut scratch.diff,
            &mut scratch.prev_row,
            &mut scratch.cell_flags,
        );

        let start_xi = scratch
            .xs
            .binary_search(&s1.x.raw())
            .expect("coord came from the same set");
        let start_yi = scratch
            .ys
            .binary_search(&s1.y.raw())
            .expect("coord came from the same set");
        let goal_xi = scratch
            .xs
            .binary_search(&e1.x.raw())
            .expect("coord came from the same set");
        let goal_yi = scratch
            .ys
            .binary_search(&e1.y.raw())
            .expect("coord came from the same set");

        // The goal cell itself is always enterable even if inside an inflated
        // obstacle boundary, so clear `BIT_FORBIDDEN` once instead of branching
        // on `(nxi, nyi) == goal` for every neighbor expansion.
        let goal_cell = goal_yi * w + goal_xi;
        scratch.cell_flags[goal_cell] &= !BIT_FORBIDDEN;

        // States are lattice indices plus the arrival direction; 4 means "no
        // direction yet" (waypoints with no port side, exempt from turn penalty).
        // When leaving a port stub, seed the arrival direction from `side_a` so
        // continuing straight out of the stub is preferred over bending at `s1`.
        let goal_x = e1.x.raw();
        let goal_y = e1.y.raw();
        let start_dir: u8 = match side_a {
            Some(Side::Right) => 0,
            Some(Side::Left) => 1,
            Some(Side::Bottom) => 2,
            Some(Side::Top) => 3,
            None => 4,
        };
        let base_states = w * h * 4;
        let num_states = base_states + usize::from(start_dir == 4);
        let start_id = if start_dir < 4 {
            ((start_yi * w + start_xi) << 2) | (start_dir as usize)
        } else {
            base_states
        };
        let stamp = scratch.next_stamp(num_states);

        let xs = &scratch.xs[..w];
        let ys = &scratch.ys[..h];
        let cell_flags = &scratch.cell_flags[..w * h];
        let slots = &mut scratch.slots[..num_states];
        let came_from = &mut scratch.came_from[..num_states];
        let open = &mut scratch.open;

        open.clear();
        slots[start_id] = Slot {
            g: 0,
            stamp,
            turns: 0,
        };
        let sx = xs[start_xi];
        let sy = ys[start_yi];
        let h0 = sx.abs_diff(goal_x) as i64 + sy.abs_diff(goal_y) as i64;
        open.push((h0, pack_tie(0, start_xi, start_yi, start_dir)));

        let mut expansions: u32 = 0;
        let mut reached: Option<usize> = None;

        while let Some((_f, tie)) = open.pop() {
            let (turns, xi, yi, dir) = unpack_tie(tie);
            let cur_cell = yi * w + xi;
            let state_id = if dir < 4 {
                (cur_cell << 2) | (dir as usize)
            } else {
                start_id
            };
            let cur_slot = &mut slots[state_id];
            let t_raw = cur_slot.turns;
            if (t_raw & CLOSED_BIT) != 0 || turns != t_raw {
                continue; // closed or stale open entry superseded by a better one
            }
            cur_slot.turns = t_raw | CLOSED_BIT;
            let g = cur_slot.g;

            if cur_cell == goal_cell {
                reached = Some(state_id);
                break;
            }
            expansions += 1;
            if expansions > options.max_expansions {
                return None;
            }

            let x = xs[xi];
            let y = ys[yi];
            let hx = x.abs_diff(goal_x) as i64;
            let hy = y.abs_diff(goal_y) as i64;
            let cur_flags = cell_flags[cur_cell];

            // Direction 0: Right (xi + 1, yi)
            if xi + 1 < w && (cur_flags & BIT_H_BLOCKED) == 0 {
                let nxi = xi + 1;
                let ncell = cur_cell + 1;
                if (cell_flags[ncell] & BIT_FORBIDDEN) == 0 {
                    let nx = xs[nxi];
                    let turn_penalty = if dir == 4 || dir == 0 {
                        0
                    } else {
                        TURN_PENALTY_RAW
                    };
                    let ng = g.saturating_add(nx - x).saturating_add(turn_penalty);
                    let nt = t_raw + u32::from(turn_penalty > 0);
                    let n_id = ncell << 2;
                    let slot = &mut slots[n_id];
                    let improved = if slot.stamp != stamp {
                        true
                    } else if (slot.turns & CLOSED_BIT) != 0 {
                        false
                    } else {
                        (ng, nt) < (slot.g, slot.turns)
                    };
                    if improved {
                        slot.stamp = stamp;
                        slot.g = ng;
                        slot.turns = nt;
                        came_from[n_id] = state_id as u32;
                        let nf = ng.saturating_add(nx.abs_diff(goal_x) as i64 + hy);
                        open.push((nf, pack_tie(nt, nxi, yi, 0)));
                    }
                }
            }

            // Direction 1: Left (xi - 1, yi)
            if xi > 0 {
                let nxi = xi - 1;
                let ncell = cur_cell - 1;
                if (cell_flags[ncell] & (BIT_H_BLOCKED | BIT_FORBIDDEN)) == 0 {
                    let nx = xs[nxi];
                    let turn_penalty = if dir == 4 || dir == 1 {
                        0
                    } else {
                        TURN_PENALTY_RAW
                    };
                    let ng = g.saturating_add(x - nx).saturating_add(turn_penalty);
                    let nt = t_raw + u32::from(turn_penalty > 0);
                    let n_id = (ncell << 2) | 1;
                    let slot = &mut slots[n_id];
                    let improved = if slot.stamp != stamp {
                        true
                    } else if (slot.turns & CLOSED_BIT) != 0 {
                        false
                    } else {
                        (ng, nt) < (slot.g, slot.turns)
                    };
                    if improved {
                        slot.stamp = stamp;
                        slot.g = ng;
                        slot.turns = nt;
                        came_from[n_id] = state_id as u32;
                        let nf = ng.saturating_add(nx.abs_diff(goal_x) as i64 + hy);
                        open.push((nf, pack_tie(nt, nxi, yi, 1)));
                    }
                }
            }

            // Direction 2: Down (xi, yi + 1)
            if yi + 1 < h && (cur_flags & BIT_V_BLOCKED) == 0 {
                let nyi = yi + 1;
                let ncell = cur_cell + w;
                if (cell_flags[ncell] & BIT_FORBIDDEN) == 0 {
                    let ny = ys[nyi];
                    let turn_penalty = if dir == 4 || dir == 2 {
                        0
                    } else {
                        TURN_PENALTY_RAW
                    };
                    let ng = g.saturating_add(ny - y).saturating_add(turn_penalty);
                    let nt = t_raw + u32::from(turn_penalty > 0);
                    let n_id = (ncell << 2) | 2;
                    let slot = &mut slots[n_id];
                    let improved = if slot.stamp != stamp {
                        true
                    } else if (slot.turns & CLOSED_BIT) != 0 {
                        false
                    } else {
                        (ng, nt) < (slot.g, slot.turns)
                    };
                    if improved {
                        slot.stamp = stamp;
                        slot.g = ng;
                        slot.turns = nt;
                        came_from[n_id] = state_id as u32;
                        let nf = ng.saturating_add(hx + ny.abs_diff(goal_y) as i64);
                        open.push((nf, pack_tie(nt, xi, nyi, 2)));
                    }
                }
            }

            // Direction 3: Up (xi, yi - 1)
            if yi > 0 {
                let nyi = yi - 1;
                let ncell = cur_cell - w;
                if (cell_flags[ncell] & (BIT_V_BLOCKED | BIT_FORBIDDEN)) == 0 {
                    let ny = ys[nyi];
                    let turn_penalty = if dir == 4 || dir == 3 {
                        0
                    } else {
                        TURN_PENALTY_RAW
                    };
                    let ng = g.saturating_add(y - ny).saturating_add(turn_penalty);
                    let nt = t_raw + u32::from(turn_penalty > 0);
                    let n_id = (ncell << 2) | 3;
                    let slot = &mut slots[n_id];
                    let improved = if slot.stamp != stamp {
                        true
                    } else if (slot.turns & CLOSED_BIT) != 0 {
                        false
                    } else {
                        (ng, nt) < (slot.g, slot.turns)
                    };
                    if improved {
                        slot.stamp = stamp;
                        slot.g = ng;
                        slot.turns = nt;
                        came_from[n_id] = state_id as u32;
                        let nf = ng.saturating_add(hx + ny.abs_diff(goal_y) as i64);
                        open.push((nf, pack_tie(nt, xi, nyi, 3)));
                    }
                }
            }
        }

        let goal_state = reached?;
        scratch.lattice.clear();
        let mut cur = goal_state;
        loop {
            if cur == start_id {
                scratch.lattice.push((start_xi, start_yi));
                break;
            }
            let cell = cur >> 2;
            scratch.lattice.push((cell % w, cell / w));
            cur = scratch.came_from[cur] as usize;
        }
        scratch.lattice.reverse();

        let mut pts: Vec<Point> = Vec::with_capacity(scratch.lattice.len() + 4);
        pts.push(a);
        if s1 != a {
            pts.push(s1);
        }
        for &(xi, yi) in &scratch.lattice {
            let p = Point::new(
                Fixed::from_raw(scratch.xs[xi]),
                Fixed::from_raw(scratch.ys[yi]),
            );
            if pts.last() == Some(&p) {
                continue;
            }
            pts.push(p);
        }
        if e1 != b {
            pts.push(e1);
        }
        pts.push(b);
        Some(merge_collinear(pts))
    })
}

/// Moves `p` by `unit * by`.
fn offset(p: Point, unit: (i64, i64), by: Fixed) -> Point {
    Point::new(
        p.x + Fixed::from_raw(unit.0.saturating_mul(by.raw())),
        p.y + Fixed::from_raw(unit.1.saturating_mul(by.raw())),
    )
}

/// Obstacles intersecting `corridor`, inflated by `clearance`, nearest to the
/// corridor center first, capped at [`OBSTACLE_CAP`], written into `out`
/// without extra heap allocations.
fn fill_relevant_obstacles(
    obstacles: &[Rect],
    corridor: Rect,
    clearance: Fixed,
    out: &mut Vec<Rect>,
) {
    out.clear();
    for o in obstacles {
        if o.intersects(corridor) || corridor.contains_point(o.center()) {
            out.push(*o);
        }
    }
    if out.len() > OBSTACLE_CAP {
        let c = corridor.center();
        let (cx2, cy2) = (c.x.raw() as i128, c.y.raw() as i128);
        out.select_nth_unstable_by_key(OBSTACLE_CAP, |o| {
            let center = o.center();
            let dx = center.x.raw() as i128 - cx2;
            let dy = center.y.raw() as i128 - cy2;
            (
                dx.abs() + dy.abs(),
                o.min_x(),
                o.min_y(),
                o.max_x(),
                o.max_y(),
            )
        });
        out.truncate(OBSTACLE_CAP);
    }
    for o in out.iter_mut() {
        *o = o.inflate(clearance);
    }
}

/// Drops duplicate consecutive points and points that continue a straight run,
/// compacting in place.
pub(crate) fn merge_collinear(mut pts: Vec<Point>) -> Vec<Point> {
    let mut w = 0usize;
    for r in 0..pts.len() {
        let p = pts[r];
        if w > 0 && pts[w - 1] == p {
            continue;
        }
        if w >= 2 {
            let a = pts[w - 2];
            let b = pts[w - 1];
            if (a.x == b.x && b.x == p.x) || (a.y == b.y && b.y == p.y) {
                w -= 1;
            }
        }
        pts[w] = p;
        w += 1;
    }
    if w == 2 && pts[0] == pts[1] {
        w = 1;
    }
    pts.truncate(w);
    pts
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixed::Size;

    fn px(v: i64) -> Fixed {
        Fixed::from_raw(v * UNITS_PER_PIXEL)
    }

    fn rect(x: i64, y: i64, w: i64, h: i64) -> Rect {
        Rect::new(Point::new(px(x), px(y)), Size::new(px(w), px(h)))
    }

    fn ref_is_forbidden(x: i64, y: i64, inflated: &[Rect]) -> bool {
        let px = Fixed::from_raw(x);
        let py = Fixed::from_raw(y);
        inflated
            .iter()
            .any(|o| o.min_x() < px && o.max_x() > px && o.min_y() < py && o.max_y() > py)
    }

    fn ref_seg_blocked(a: Point, b: Point, inflated: &[Rect]) -> bool {
        if a.x == b.x {
            let (y1, y2) = (a.y.min(b.y), a.y.max(b.y));
            inflated
                .iter()
                .any(|o| o.min_x() < a.x && o.max_x() > a.x && y1 < o.max_y() && y2 > o.min_y())
        } else {
            let (x1, x2) = (a.x.min(b.x), a.x.max(b.x));
            inflated
                .iter()
                .any(|o| o.min_y() < a.y && o.max_y() > a.y && x1 < o.max_x() && x2 > o.min_x())
        }
    }

    #[test]
    fn precomputed_lattice_flags_match_reference_on_touching_overlapping_and_degenerate_rects() {
        let inflated = vec![
            rect(0, 0, 40, 40),    // normal
            rect(40, 0, 40, 40),   // touching right edge of first
            rect(20, 20, 40, 40),  // overlapping both
            rect(100, 10, 0, 30),  // degenerate zero width
            rect(10, 100, 30, 0),  // degenerate zero height
            rect(50, 50, -10, 20), // degenerate negative width
            rect(-20, -20, 15, 5), // negative coords
        ];
        let mut xs = vec![px(-30).raw(), px(120).raw()];
        let mut ys = vec![px(-30).raw(), px(120).raw()];
        for o in &inflated {
            xs.push(o.min_x().raw());
            xs.push(o.max_x().raw());
            ys.push(o.min_y().raw());
            ys.push(o.max_y().raw());
        }
        xs.sort_unstable();
        xs.dedup();
        ys.sort_unstable();
        ys.dedup();

        let mut diff = Vec::new();
        let mut prev_row = Vec::new();
        let mut flags = Vec::new();
        precompute_lattice_flags(&xs, &ys, &inflated, &mut diff, &mut prev_row, &mut flags);
        assert!(
            diff.iter().all(|&d| d == [0; 4]),
            "diff scratch buffer must be left clean (all zero) for subsequent calls"
        );

        let w = xs.len();
        let h = ys.len();
        for yi in 0..h {
            for xi in 0..w {
                let idx = yi * w + xi;
                let got_forb = (flags[idx] & BIT_FORBIDDEN) != 0;
                let exp_forb = ref_is_forbidden(xs[xi], ys[yi], &inflated);
                assert_eq!(got_forb, exp_forb, "forbidden mismatch at ({xi}, {yi})");

                if xi + 1 < w {
                    let got_h = (flags[idx] & BIT_H_BLOCKED) != 0;
                    let a = Point::new(Fixed::from_raw(xs[xi]), Fixed::from_raw(ys[yi]));
                    let b = Point::new(Fixed::from_raw(xs[xi + 1]), Fixed::from_raw(ys[yi]));
                    let exp_h = ref_seg_blocked(a, b, &inflated);
                    assert_eq!(got_h, exp_h, "h_blocked mismatch at ({xi}, {yi})");
                }
                if yi + 1 < h {
                    let got_v = (flags[idx] & BIT_V_BLOCKED) != 0;
                    let a = Point::new(Fixed::from_raw(xs[xi]), Fixed::from_raw(ys[yi]));
                    let b = Point::new(Fixed::from_raw(xs[xi]), Fixed::from_raw(ys[yi + 1]));
                    let exp_v = ref_seg_blocked(a, b, &inflated);
                    assert_eq!(got_v, exp_v, "v_blocked mismatch at ({xi}, {yi})");
                }
            }
        }
    }
}
