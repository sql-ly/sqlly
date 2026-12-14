//! Snapping, alignment, distribution and resize math.
//!
//! Everything here is a pure function over world rects: the controller feeds a
//! drag's raw translation through [`snap_translation`], and maps align and
//! distribute commands through [`align_moves`] and [`distribute_moves`], which
//! each yield the per-entity positions of one `MoveEntities` action. Nothing in
//! this module reads the document or the clock.

use std::collections::BTreeMap;

use sqlly_diagram_geometry::{Fixed, Point, Rect, Size};
use sqlly_diagram_model::EntityId;

/// Which grip of a frame a resize drags.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ResizeHandle {
    /// Top-left corner.
    NorthWest,
    /// Top edge midpoint.
    North,
    /// Top-right corner.
    NorthEast,
    /// Right edge midpoint.
    East,
    /// Bottom-right corner.
    SouthEast,
    /// Bottom edge midpoint.
    South,
    /// Bottom-left corner.
    SouthWest,
    /// Left edge midpoint.
    West,
}

impl ResizeHandle {
    /// All eight grips, clockwise from the top-left corner.
    pub const ALL: [ResizeHandle; 8] = [
        ResizeHandle::NorthWest,
        ResizeHandle::North,
        ResizeHandle::NorthEast,
        ResizeHandle::East,
        ResizeHandle::SouthEast,
        ResizeHandle::South,
        ResizeHandle::SouthWest,
        ResizeHandle::West,
    ];

    /// True when the grip moves the left edge.
    pub const fn touches_west(self) -> bool {
        matches!(
            self,
            ResizeHandle::NorthWest | ResizeHandle::SouthWest | ResizeHandle::West
        )
    }

    /// True when the grip moves the right edge.
    pub const fn touches_east(self) -> bool {
        matches!(
            self,
            ResizeHandle::NorthEast | ResizeHandle::SouthEast | ResizeHandle::East
        )
    }

    /// True when the grip moves the top edge.
    pub const fn touches_north(self) -> bool {
        matches!(
            self,
            ResizeHandle::NorthWest | ResizeHandle::North | ResizeHandle::NorthEast
        )
    }

    /// True when the grip moves the bottom edge.
    pub const fn touches_south(self) -> bool {
        matches!(
            self,
            ResizeHandle::SouthWest | ResizeHandle::South | ResizeHandle::SouthEast
        )
    }
}

/// Snapping choices for drags.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnapOptions {
    /// Master switch; off means every drag follows the pointer exactly.
    pub enabled: bool,
    /// Snap to a world-space grid of this many pixels, on an axis that found
    /// no object to snap to. `None` disables grid snapping.
    pub grid: Option<f64>,
    /// Snap the dragged frames' left/center/right and top/middle/bottom lines
    /// to the same lines of stationary frames within `threshold`.
    pub to_objects: bool,
    /// How close (world px) a line must be to snap.
    pub threshold: f64,
}

impl Default for SnapOptions {
    fn default() -> Self {
        SnapOptions {
            enabled: true,
            grid: None,
            to_objects: true,
            threshold: 6.0,
        }
    }
}

/// A guide line shown while a drag is snapped to another object: vertical
/// when both ends share an x, horizontal when they share a y.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SnapGuide {
    /// One end.
    pub from: Point,
    /// The other end.
    pub to: Point,
}

/// The outcome of snapping one translation: the adjusted delta and the guides
/// to draw for it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SnapResult {
    /// Horizontal delta after snapping.
    pub dx: Fixed,
    /// Vertical delta after snapping.
    pub dy: Fixed,
    /// Guides for the object snaps that applied (grid snaps draw nothing).
    pub guides: Vec<SnapGuide>,
}

/// The best object snap found on one axis.
struct AxisSnap {
    shift: Fixed,
    line: Fixed,
    other: Rect,
}

/// One stationary snap line pre-extracted from an obstacle rect.
#[derive(Clone, Copy, Debug)]
struct SnapLine {
    coord: Fixed,
    other_idx: usize,
    slot: u8,
    other: Rect,
}

/// Pre-sorted stationary snap lines for O(M log N) snapping across drag frames.
///
/// Deduplicating identical coordinates after sorting by `(coord, other_idx, slot)`
/// preserves 100% exact tie-breaking with [`snap_translation`]: among stationary
/// lines sharing a coordinate, the earliest `(other_idx, slot)` always wins.
#[derive(Clone, Debug, Default)]
pub(crate) struct SnapIndex {
    moving: Vec<Rect>,
    x_lines: Vec<SnapLine>,
    y_lines: Vec<SnapLine>,
}

impl SnapIndex {
    pub(crate) fn new(moving: Vec<Rect>, others: &[Rect]) -> Self {
        let mut x_lines = Vec::with_capacity(others.len() * 3);
        let mut y_lines = Vec::with_capacity(others.len() * 3);
        for (other_idx, &other) in others.iter().enumerate() {
            let xs = axis_lines(other, true);
            for (slot, coord) in xs.into_iter().enumerate() {
                x_lines.push(SnapLine {
                    coord,
                    other_idx,
                    slot: slot as u8,
                    other,
                });
            }
            let ys = axis_lines(other, false);
            for (slot, coord) in ys.into_iter().enumerate() {
                y_lines.push(SnapLine {
                    coord,
                    other_idx,
                    slot: slot as u8,
                    other,
                });
            }
        }
        x_lines.sort_unstable_by_key(|l| (l.coord, l.other_idx, l.slot));
        x_lines.dedup_by_key(|l| l.coord);
        y_lines.sort_unstable_by_key(|l| (l.coord, l.other_idx, l.slot));
        y_lines.dedup_by_key(|l| l.coord);
        SnapIndex {
            moving,
            x_lines,
            y_lines,
        }
    }

    pub(crate) fn snap(&self, delta: (Fixed, Fixed), options: &SnapOptions) -> SnapResult {
        let mut result = SnapResult {
            dx: delta.0,
            dy: delta.1,
            guides: Vec::new(),
        };
        if !options.enabled || self.moving.is_empty() {
            return result;
        }

        let threshold = Fixed::from_f64(options.threshold.max(0.0)).unwrap_or(Fixed::ZERO);
        let snap_x = options
            .to_objects
            .then(|| best_axis_snap_indexed(&self.moving, &self.x_lines, delta, threshold, true))
            .flatten();
        let snap_y = options
            .to_objects
            .then(|| best_axis_snap_indexed(&self.moving, &self.y_lines, delta, threshold, false))
            .flatten();

        finish_snap(&self.moving, delta, options, snap_x, snap_y, &mut result);
        result
    }
}

fn finish_snap(
    moving: &[Rect],
    delta: (Fixed, Fixed),
    options: &SnapOptions,
    snap_x: Option<AxisSnap>,
    snap_y: Option<AxisSnap>,
    result: &mut SnapResult,
) {
    if let Some(snap) = snap_x {
        result.dx = delta.0 + snap.shift;
        let moved = moving[0].translate(result.dx, delta.1);
        let y0 = moved.min_y().min(snap.other.min_y());
        let y1 = moved.max_y().max(snap.other.max_y());
        result.guides.push(SnapGuide {
            from: Point::new(snap.line, y0),
            to: Point::new(snap.line, y1),
        });
    } else {
        result.dx = snap_to_grid(moving[0].min_x(), delta.0, options.grid);
    }

    if let Some(snap) = snap_y {
        result.dy = delta.1 + snap.shift;
        let moved = moving[0].translate(result.dx, result.dy);
        let x0 = moved.min_x().min(snap.other.min_x());
        let x1 = moved.max_x().max(snap.other.max_x());
        result.guides.push(SnapGuide {
            from: Point::new(x0, snap.line),
            to: Point::new(x1, snap.line),
        });
    } else {
        result.dy = snap_to_grid(moving[0].min_y(), delta.1, options.grid);
    }
}

/// Binary-search nearest line-to-line snap on one axis with exact deterministic
/// tie-breaking `(distance, moving_idx, other_idx, moving_slot, other_slot)`.
fn best_axis_snap_indexed(
    moving: &[Rect],
    lines: &[SnapLine],
    delta: (Fixed, Fixed),
    threshold: Fixed,
    horizontal: bool,
) -> Option<AxisSnap> {
    if lines.is_empty() {
        return None;
    }
    let mut best: Option<(Fixed, usize, usize, u8, u8, AxisSnap)> = None;
    for (moving_idx, rect) in moving.iter().enumerate() {
        let moved = rect.translate(delta.0, delta.1);
        let moving_lines = axis_lines(moved, horizontal);
        for (moving_slot, moving_line) in moving_lines.into_iter().enumerate() {
            let max_dist = best.as_ref().map_or(threshold, |b| b.0);
            let lo = Fixed::from_raw(moving_line.raw().saturating_sub(max_dist.raw()));
            let hi = Fixed::from_raw(moving_line.raw().saturating_add(max_dist.raw()));
            let start = lines.partition_point(|l| l.coord < lo);
            for l in &lines[start..] {
                if l.coord > hi {
                    break;
                }
                let shift = l.coord - moving_line;
                let distance = shift.abs();
                if distance > threshold {
                    continue;
                }
                let key = (distance, moving_idx, l.other_idx, moving_slot as u8, l.slot);
                let is_better = best
                    .as_ref()
                    .is_none_or(|b| key < (b.0, b.1, b.2, b.3, b.4));
                if is_better {
                    best = Some((
                        key.0,
                        key.1,
                        key.2,
                        key.3,
                        key.4,
                        AxisSnap {
                            shift,
                            line: l.coord,
                            other: l.other,
                        },
                    ));
                }
            }
        }
    }
    best.map(|(_, _, _, _, _, snap)| snap)
}

/// Snaps the translation `delta` of the `moving` frames against the
/// stationary `others`, honoring `options`. Each axis snaps independently:
/// the nearest stationary line within the threshold wins, and an axis with no
/// such line falls back to the grid (when one is configured).
pub fn snap_translation(
    moving: &[Rect],
    others: &[Rect],
    delta: (Fixed, Fixed),
    options: &SnapOptions,
) -> SnapResult {
    let mut result = SnapResult {
        dx: delta.0,
        dy: delta.1,
        guides: Vec::new(),
    };
    if !options.enabled || moving.is_empty() {
        return result;
    }

    let threshold = Fixed::from_f64(options.threshold.max(0.0)).unwrap_or(Fixed::ZERO);
    let snap_x = options
        .to_objects
        .then(|| best_axis_snap(moving, others, delta, threshold, true))
        .flatten();
    let snap_y = options
        .to_objects
        .then(|| best_axis_snap(moving, others, delta, threshold, false))
        .flatten();

    finish_snap(moving, delta, options, snap_x, snap_y, &mut result);
    result
}

/// The nearest line-to-line snap on one axis, or `None` when nothing is in range.
fn best_axis_snap(
    moving: &[Rect],
    others: &[Rect],
    delta: (Fixed, Fixed),
    threshold: Fixed,
    horizontal: bool,
) -> Option<AxisSnap> {
    let mut best: Option<(Fixed, AxisSnap)> = None;
    for rect in moving {
        let moved = rect.translate(delta.0, delta.1);
        let moving_lines = axis_lines(moved, horizontal);
        for other in others {
            for moving_line in moving_lines {
                for line in axis_lines(*other, horizontal) {
                    let shift = line - moving_line;
                    let distance = shift.abs();
                    if distance <= threshold
                        && best
                            .as_ref()
                            .is_none_or(|(best_distance, _)| distance < *best_distance)
                    {
                        best = Some((
                            distance,
                            AxisSnap {
                                shift,
                                line,
                                other: *other,
                            },
                        ));
                    }
                }
            }
        }
    }
    best.map(|(_, snap)| snap)
}

/// The leading, center and trailing lines of `rect` on one axis.
fn axis_lines(rect: Rect, horizontal: bool) -> [Fixed; 3] {
    if horizontal {
        [rect.min_x(), rect.center().x, rect.max_x()]
    } else {
        [rect.min_y(), rect.center().y, rect.max_y()]
    }
}

/// Rounds `origin + delta` to the nearest grid multiple of `step` and returns
/// the delta that lands there. A non-finite or non-positive step leaves the
/// delta alone.
fn snap_to_grid(origin: Fixed, delta: Fixed, step: Option<f64>) -> Fixed {
    let Some(step) = step.filter(|step| step.is_finite() && *step > 0.0) else {
        return delta;
    };
    let target = origin.to_f64() + delta.to_f64();
    let snapped = (target / step).round() * step;
    Fixed::from_f64(snapped - origin.to_f64()).unwrap_or(delta)
}

/// An alignment edge for a multi-selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    /// Line the left edges up on the leftmost one.
    Left,
    /// Line the horizontal centers up on their midpoints.
    HCenter,
    /// Line the right edges up on the rightmost one.
    Right,
    /// Line the top edges up on the topmost one.
    Top,
    /// Line the vertical centers up on their midpoints.
    VCenter,
    /// Line the bottom edges up on the bottommost one.
    Bottom,
}

/// Alias for [`Align`] used by controller alignment helpers.
pub type AlignKind = Align;

/// Where each entity must move to align `rects` on `align`. Returns only the
/// entities whose position changes, in entity id order, so the caller can
/// stage one `MoveEntities` action (or nothing when already aligned).
pub fn align_moves(rects: &BTreeMap<EntityId, Rect>, align: Align) -> Vec<(EntityId, Point)> {
    let Some(anchor) = alignment_target(rects, align) else {
        return Vec::new();
    };
    rects
        .iter()
        .filter_map(|(entity, rect)| {
            let position = match align {
                Align::Left => Point::new(anchor, rect.min_y()),
                Align::HCenter => Point::new(anchor - rect.size.w / 2, rect.min_y()),
                Align::Right => Point::new(anchor - rect.size.w, rect.min_y()),
                Align::Top => Point::new(rect.min_x(), anchor),
                Align::VCenter => Point::new(rect.min_x(), anchor - rect.size.h / 2),
                Align::Bottom => Point::new(rect.min_x(), anchor - rect.size.h),
            };
            (position != rect.origin).then_some((*entity, position))
        })
        .collect()
}

/// The coordinate every frame aligns to: the leading extreme for the
/// leading alignments, the trailing extreme for the trailing ones, and the
/// midpoint of the selection's bounding box for the center ones.
fn alignment_target(rects: &BTreeMap<EntityId, Rect>, align: Align) -> Option<Fixed> {
    let bounds = rects.values().copied().reduce(|a, b| a.union(b))?;
    Some(match align {
        Align::Left => bounds.min_x(),
        Align::Right => bounds.max_x(),
        Align::Top => bounds.min_y(),
        Align::Bottom => bounds.max_y(),
        Align::HCenter => bounds.origin.x + bounds.size.w / 2,
        Align::VCenter => bounds.origin.y + bounds.size.h / 2,
    })
}

/// The axis to distribute along.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DistributeAxis {
    /// Even horizontal gaps.
    Horizontal,
    /// Even vertical gaps.
    Vertical,
}

/// Where each entity must move to distribute `rects` evenly along `axis`,
/// keeping the first and last frames where they are. Returns only the
/// entities whose position changes, in entity id order. Fewer than three
/// frames yield nothing: there is no gap to even out.
pub fn distribute_moves(
    rects: &BTreeMap<EntityId, Rect>,
    axis: DistributeAxis,
) -> Vec<(EntityId, Point)> {
    if rects.len() < 3 {
        return Vec::new();
    }
    let center_of = |rect: Rect| match axis {
        DistributeAxis::Horizontal => rect.center().x,
        DistributeAxis::Vertical => rect.center().y,
    };
    let mut ordered: Vec<(EntityId, Rect)> = rects
        .iter()
        .map(|(entity, rect)| (*entity, *rect))
        .collect();
    ordered.sort_by_key(|(_, rect)| center_of(*rect));

    let first = center_of(ordered[0].1);
    let last = center_of(ordered[ordered.len() - 1].1);
    // Integer interpolation keeps every slot on the 1/16 px grid, so the
    // committed positions never depend on float rounding. The span times a
    // slot index can exceed i64 for far-flung coordinates, hence i128.
    let span = last.raw() as i128 - first.raw() as i128;
    let slots = ordered.len() as i128 - 1;
    ordered
        .into_iter()
        .enumerate()
        .filter_map(|(index, (entity, rect))| {
            let offset = (span * index as i128 / slots).clamp(i64::MIN as i128, i64::MAX as i128);
            let target = Fixed::from_raw(first.raw().saturating_add(offset as i64));
            let (x, y) = match axis {
                DistributeAxis::Horizontal => {
                    (rect.min_x() + (target - center_of(rect)), rect.min_y())
                }
                DistributeAxis::Vertical => {
                    (rect.min_x(), rect.min_y() + (target - center_of(rect)))
                }
            };
            let position = Point::new(x, y);
            (position != rect.origin).then_some((entity, position))
        })
        .collect()
}

/// The world point where `handle`'s grip sits on `rect`.
pub fn resize_anchor(rect: Rect, handle: ResizeHandle) -> Point {
    let x = if handle.touches_west() {
        rect.min_x()
    } else if handle.touches_east() {
        rect.max_x()
    } else {
        rect.center().x
    };
    let y = if handle.touches_north() {
        rect.min_y()
    } else if handle.touches_south() {
        rect.max_y()
    } else {
        rect.center().y
    };
    Point::new(x, y)
}

/// Resizes `original` by dragging `handle` to `pointer`, never letting the
/// frame shrink below `min` or fold over the grip's opposite edge.
pub fn resize_rect(original: Rect, handle: ResizeHandle, pointer: Point, min: Size) -> Rect {
    let (mut x0, mut y0) = (original.min_x(), original.min_y());
    let (mut x1, mut y1) = (original.max_x(), original.max_y());
    if handle.touches_west() {
        x0 = pointer.x.min(x1 - min.w);
    }
    if handle.touches_east() {
        x1 = pointer.x.max(x0 + min.w);
    }
    if handle.touches_north() {
        y0 = pointer.y.min(y1 - min.h);
    }
    if handle.touches_south() {
        y1 = pointer.y.max(y0 + min.h);
    }
    Rect::from_corners(Point::new(x0, y0), Point::new(x1, y1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfix::fx;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect::new(Point::new(fx(x), fx(y)), Size::new(fx(w), fx(h)))
    }

    fn maps(rects: &[(EntityId, Rect)]) -> BTreeMap<EntityId, Rect> {
        rects.iter().copied().collect()
    }

    fn id(n: u128) -> EntityId {
        EntityId::new(crate::testfix::uuid(n))
    }

    #[test]
    fn snap_pulls_the_nearest_line_within_threshold() {
        let moving = [rect(100.0, 100.0, 50.0, 40.0)];
        let others = [rect(200.0, 200.0, 80.0, 40.0)];
        // Dragging 10px right lands moving at 110..160 (center 135); the other
        // left edge sits at 200, which is 40px from the right edge — out of range.
        let far = snap_translation(
            &moving,
            &others,
            (fx(10.0), fx(0.0)),
            &SnapOptions::default(),
        );
        assert_eq!((far.dx, far.dy), (fx(10.0), fx(0.0)));
        assert!(far.guides.is_empty());

        // Dragging 97px right lands the moving left edge at 197: 3px from 200, so it snaps.
        let near = snap_translation(
            &moving,
            &others,
            (fx(97.0), fx(0.0)),
            &SnapOptions::default(),
        );
        assert_eq!(near.dx, fx(100.0), "the left edges line up");
        assert_eq!(near.dy, fx(0.0));
        assert_eq!(near.guides.len(), 1);
        assert!(
            near.guides[0].from.x == near.guides[0].to.x,
            "a vertical guide"
        );
    }

    #[test]
    fn snap_axes_are_independent_and_disabled_means_off() {
        let moving = [rect(0.0, 0.0, 40.0, 40.0)];
        let others = [rect(45.0, 5.0, 40.0, 40.0)];
        let snapped = snap_translation(
            &moving,
            &others,
            (fx(1.0), fx(1.0)),
            &SnapOptions::default(),
        );
        assert_eq!(
            (snapped.dx, snapped.dy),
            (fx(5.0), fx(5.0)),
            "both axes snap"
        );
        assert_eq!(snapped.guides.len(), 2);

        let off = SnapOptions {
            enabled: false,
            ..SnapOptions::default()
        };
        let raw = snap_translation(&moving, &others, (fx(1.0), fx(1.0)), &off);
        assert_eq!((raw.dx, raw.dy), (fx(1.0), fx(1.0)));
        assert!(raw.guides.is_empty());
    }

    #[test]
    fn grid_snaps_only_where_no_object_was_found() {
        let moving = [rect(3.0, 7.0, 40.0, 40.0)];
        let options = SnapOptions {
            grid: Some(10.0),
            ..SnapOptions::default()
        };
        let snapped = snap_translation(&moving, &[], (fx(4.0), fx(4.0)), &options);
        // 3 + 4 = 7 -> 10; 7 + 4 = 11 -> 10.
        assert_eq!((snapped.dx, snapped.dy), (fx(7.0), fx(3.0)));
        assert!(snapped.guides.is_empty(), "grid snaps draw no guide");
    }

    #[test]
    fn align_yields_one_move_per_changed_entity() {
        let rects = maps(&[
            (id(1), rect(0.0, 0.0, 40.0, 40.0)),
            (id(2), rect(100.0, 50.0, 60.0, 20.0)),
        ]);
        let moves = align_moves(&rects, Align::Left);
        assert_eq!(
            moves.len(),
            1,
            "the leftmost frame already sits on the line"
        );
        assert_eq!(moves[0].0, id(2));
        assert_eq!(
            moves[0].1.y,
            fx(50.0),
            "alignment never moves the other axis"
        );

        let centered = align_moves(&rects, Align::VCenter);
        assert_eq!(centered.len(), 2);
        for (entity, position) in centered {
            assert_eq!(
                position.x,
                rects[&entity].min_x(),
                "vertical centering never moves x"
            );
        }
        assert!(
            align_moves(&rects, Align::Top)
                .iter()
                .all(|(entity, _)| *entity != id(1))
        );
    }

    #[test]
    fn distribute_evens_the_gaps_and_keeps_the_ends() {
        let rects = maps(&[
            (id(1), rect(0.0, 0.0, 20.0, 20.0)),
            (id(2), rect(100.0, 0.0, 20.0, 20.0)),
            (id(3), rect(140.0, 0.0, 20.0, 20.0)),
        ]);
        let moves = distribute_moves(&rects, DistributeAxis::Horizontal);
        assert_eq!(moves.len(), 1, "only the middle frame moves");
        assert_eq!(moves[0].0, id(2));
        // Centers 10, 150: the middle lands at 80, so its left edge is at 70.
        assert_eq!(moves[0].1.x, fx(70.0));
        assert!(distribute_moves(&rects, DistributeAxis::Vertical).is_empty());
    }

    #[test]
    fn distribute_needs_three_frames() {
        let rects = maps(&[
            (id(1), rect(0.0, 0.0, 20.0, 20.0)),
            (id(2), rect(100.0, 0.0, 20.0, 20.0)),
        ]);
        assert!(distribute_moves(&rects, DistributeAxis::Horizontal).is_empty());
    }

    #[test]
    fn resize_respects_the_minimum_and_the_opposite_edge() {
        let original = rect(100.0, 100.0, 80.0, 40.0);
        let min = Size::new(fx(40.0), fx(28.0));
        // Dragging the west grip far to the right cannot fold past the east edge.
        let clamped = resize_rect(
            original,
            ResizeHandle::West,
            Point::new(fx(500.0), fx(0.0)),
            min,
        );
        assert_eq!(
            clamped.min_x(),
            fx(140.0),
            "80 wide shrinks to the 40 minimum"
        );
        assert_eq!(clamped.max_x(), fx(180.0), "the east edge stays put");
        // Dragging the south-east grip grows both dimensions.
        let grown = resize_rect(
            original,
            ResizeHandle::SouthEast,
            Point::new(fx(300.0), fx(260.0)),
            min,
        );
        assert_eq!((grown.size.w, grown.size.h), (fx(200.0), fx(160.0)));
        assert_eq!(grown.origin, original.origin);
        // A north-west drag moves the origin.
        let moved = resize_rect(
            original,
            ResizeHandle::NorthWest,
            Point::new(fx(80.0), fx(60.0)),
            min,
        );
        assert_eq!((moved.min_x(), moved.min_y()), (fx(80.0), fx(60.0)));
        assert_eq!((moved.size.w, moved.size.h), (fx(100.0), fx(80.0)));
    }

    #[test]
    fn resize_anchor_places_all_eight_grips() {
        let r = rect(10.0, 20.0, 100.0, 40.0);
        assert_eq!(
            resize_anchor(r, ResizeHandle::NorthWest),
            Point::new(fx(10.0), fx(20.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::North),
            Point::new(fx(60.0), fx(20.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::NorthEast),
            Point::new(fx(110.0), fx(20.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::East),
            Point::new(fx(110.0), fx(40.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::SouthEast),
            Point::new(fx(110.0), fx(60.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::South),
            Point::new(fx(60.0), fx(60.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::SouthWest),
            Point::new(fx(10.0), fx(60.0))
        );
        assert_eq!(
            resize_anchor(r, ResizeHandle::West),
            Point::new(fx(10.0), fx(40.0))
        );
    }

    #[test]
    fn snap_index_matches_snap_translation_including_tie_breaking() {
        let moving = vec![rect(10.0, 20.0, 40.0, 30.0), rect(80.0, 100.0, 60.0, 40.0)];
        // Multiple stationary rects with duplicate coordinates and equidistant lines.
        let others = vec![
            rect(200.0, 10.0, 40.0, 50.0),
            rect(200.0, 300.0, 80.0, 40.0),
            rect(206.0, 50.0, 40.0, 40.0),
            rect(144.0, 104.0, 50.0, 20.0),
        ];
        let index = SnapIndex::new(moving.clone(), &others);
        let options = SnapOptions {
            enabled: true,
            grid: Some(10.0),
            to_objects: true,
            threshold: 6.0,
        };
        for dx_i in [-5, 0, 3, 50, 93, 103, 150, 190, 193, 196] {
            for dy_i in [-10, 0, 2, 4, 25, 80] {
                let delta = (fx(dx_i as f64), fx(dy_i as f64));
                let expected = snap_translation(&moving, &others, delta, &options);
                let actual = index.snap(delta, &options);
                assert_eq!(actual, expected, "mismatch for delta=({dx_i}, {dy_i})");
            }
        }
    }
}
