//! Fixed-point coordinate primitives shared by camera, hit testing, routing and layout.
//!
//! All world coordinates are logical pixels in signed 1/16-unit fixed point. The
//! model crate's `LogicalPx(i64)` maps 1:1 by integer value: `Fixed::from_raw(logical.0)`
//! and `fixed.raw() == logical.0`, with no scaling involved on either side.

/// Raw fixed-point units per logical pixel.
pub const UNITS_PER_PIXEL: i64 = 16;

/// Maximum coordinate magnitude in logical pixels (2^43), mirroring the model
/// contract's `LogicalPx::from_f64` bound.
pub const MAX_COORD_LOGICAL: f64 = 8_796_093_022_208.0;

/// Signed fixed-point scalar: 1/16 logical pixel, stored as `i64`.
///
/// The model crate's `LogicalPx(i64)` maps 1:1 by integer value
/// (`Fixed::from_raw(logical.0)` / `fixed.raw() == logical.0`).
///
/// Arithmetic saturates at `i64` bounds instead of panicking; conversions from
/// `f64` are fallible and reject non-finite and out-of-range values.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Fixed(i64);

impl Fixed {
    /// Zero.
    pub const ZERO: Fixed = Fixed(0);
    /// One logical pixel.
    pub const ONE: Fixed = Fixed(UNITS_PER_PIXEL);

    /// Wraps a raw 1/16-pixel value.
    pub const fn from_raw(raw: i64) -> Self {
        Fixed(raw)
    }

    /// The raw 1/16-pixel value.
    pub const fn raw(self) -> i64 {
        self.0
    }

    /// Converts logical pixels, rounding to the nearest 1/16 unit (halves away
    /// from zero). Returns `None` for non-finite input or magnitudes above
    /// 2^43 logical pixels.
    pub fn from_f64(v: f64) -> Option<Self> {
        if !v.is_finite() || v.abs() > MAX_COORD_LOGICAL {
            return None;
        }
        Some(Fixed((v * UNITS_PER_PIXEL as f64).round() as i64))
    }

    /// The value in logical pixels.
    pub fn to_f64(self) -> f64 {
        self.0 as f64 / UNITS_PER_PIXEL as f64
    }

    /// Absolute value (saturates to `i64::MAX` for `i64::MIN`).
    pub const fn abs(self) -> Self {
        Fixed::from_raw(self.0.saturating_abs())
    }

    /// Smaller of the two values.
    pub const fn min(self, other: Self) -> Self {
        Fixed::from_raw(if self.0 <= other.0 { self.0 } else { other.0 })
    }

    /// Larger of the two values.
    pub const fn max(self, other: Self) -> Self {
        Fixed::from_raw(if self.0 >= other.0 { self.0 } else { other.0 })
    }

    /// Clamps into `lo..=hi`; a reversed range clamps to `lo`.
    pub const fn clamp(self, lo: Self, hi: Self) -> Self {
        self.max(lo).min(hi)
    }
}

impl core::ops::Add for Fixed {
    type Output = Fixed;
    fn add(self, rhs: Fixed) -> Fixed {
        Fixed::from_raw(self.0.saturating_add(rhs.0))
    }
}

impl core::ops::Sub for Fixed {
    type Output = Fixed;
    fn sub(self, rhs: Fixed) -> Fixed {
        Fixed::from_raw(self.0.saturating_sub(rhs.0))
    }
}

impl core::ops::Neg for Fixed {
    type Output = Fixed;
    fn neg(self) -> Fixed {
        Fixed::from_raw(self.0.wrapping_neg())
    }
}

impl core::ops::AddAssign for Fixed {
    fn add_assign(&mut self, rhs: Fixed) {
        *self = *self + rhs;
    }
}

impl core::ops::Mul<i64> for Fixed {
    type Output = Fixed;
    fn mul(self, rhs: i64) -> Fixed {
        Fixed::from_raw(self.0.saturating_mul(rhs))
    }
}

impl core::ops::Div<i64> for Fixed {
    type Output = Fixed;
    /// Truncating integer division; panics on a zero divisor like `i64`.
    fn div(self, rhs: i64) -> Fixed {
        Fixed::from_raw(self.0 / rhs)
    }
}

impl core::iter::Sum for Fixed {
    fn sum<I: Iterator<Item = Fixed>>(iter: I) -> Fixed {
        iter.fold(Fixed::ZERO, |a, b| a + b)
    }
}

/// A position in world space, in logical pixels.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Point {
    /// Horizontal coordinate.
    pub x: Fixed,
    /// Vertical coordinate (y grows downward, matching screen space).
    pub y: Fixed,
}

impl Point {
    /// The origin.
    pub const ORIGIN: Point = Point {
        x: Fixed::ZERO,
        y: Fixed::ZERO,
    };

    /// Builds a point.
    pub const fn new(x: Fixed, y: Fixed) -> Self {
        Point { x, y }
    }

    /// Moves by `dx, dy`.
    pub fn translate(self, dx: Fixed, dy: Fixed) -> Self {
        Point {
            x: self.x + dx,
            y: self.y + dy,
        }
    }

    /// The coordinates as logical-pixel floats.
    pub fn as_f64(self) -> (f64, f64) {
        (self.x.to_f64(), self.y.to_f64())
    }
}

/// A card extent in world space, in logical pixels.
#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct Size {
    /// Width.
    pub w: Fixed,
    /// Height.
    pub h: Fixed,
}

impl Size {
    /// The zero size.
    pub const ZERO: Size = Size {
        w: Fixed::ZERO,
        h: Fixed::ZERO,
    };

    /// Builds a size.
    pub const fn new(w: Fixed, h: Fixed) -> Self {
        Size { w, h }
    }

    /// True when either dimension is not positive.
    pub fn is_empty(self) -> bool {
        self.w <= Fixed::ZERO || self.h <= Fixed::ZERO
    }

    /// The dimensions as logical-pixel floats.
    pub fn as_f64(self) -> (f64, f64) {
        (self.w.to_f64(), self.h.to_f64())
    }
}

/// An axis-aligned world-space rectangle: `origin` plus `size`.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct Rect {
    /// Top-left corner (y grows downward).
    pub origin: Point,
    /// Extent.
    pub size: Size,
}

impl Rect {
    /// Builds a rectangle from origin and size. Negative extents are normalized
    /// by `from_corners`; here they stay as given.
    pub const fn new(origin: Point, size: Size) -> Self {
        Rect { origin, size }
    }

    /// The bounding rectangle of two corners, either corner order.
    pub fn from_corners(a: Point, b: Point) -> Self {
        Rect {
            origin: Point::new(a.x.min(b.x), a.y.min(b.y)),
            size: Size::new((b.x - a.x).abs(), (b.y - a.y).abs()),
        }
    }

    /// The smallest axis-aligned rectangle covering the segment `a -> b`,
    /// inflated by `thickness` on every side (a zero-length segment plus a
    /// thickness of t yields a 2t x 2t rect).
    pub fn spanning_segment(a: Point, b: Point, thickness: Fixed) -> Self {
        let base = Rect::from_corners(a, b);
        base.inflate(thickness)
    }

    /// Left edge.
    pub fn min_x(&self) -> Fixed {
        self.origin.x
    }

    /// Top edge.
    pub fn min_y(&self) -> Fixed {
        self.origin.y
    }

    /// Right edge.
    pub fn max_x(&self) -> Fixed {
        self.origin.x + self.size.w
    }

    /// Bottom edge.
    pub fn max_y(&self) -> Fixed {
        self.origin.y + self.size.h
    }

    /// Width.
    pub fn width(&self) -> Fixed {
        self.size.w
    }

    /// Height.
    pub fn height(&self) -> Fixed {
        self.size.h
    }

    /// Center point.
    pub fn center(&self) -> Point {
        Point::new(
            self.origin.x + self.size.w / 2,
            self.origin.y + self.size.h / 2,
        )
    }

    /// True when either dimension is not positive.
    pub fn is_empty(&self) -> bool {
        self.size.is_empty()
    }

    /// True when `p` is inside or on the boundary; an empty rectangle contains
    /// nothing.
    pub fn contains_point(&self, p: Point) -> bool {
        if self.is_empty() {
            return false;
        }
        p.x >= self.min_x() && p.x <= self.max_x() && p.y >= self.min_y() && p.y <= self.max_y()
    }

    /// True when the rectangles touch or overlap; empty rectangles never
    /// intersect.
    pub fn intersects(&self, other: Rect) -> bool {
        if self.is_empty() || other.is_empty() {
            return false;
        }
        self.min_x() <= other.max_x()
            && self.max_x() >= other.min_x()
            && self.min_y() <= other.max_y()
            && self.max_y() >= other.min_y()
    }

    /// The overlap area, or `None` when they do not intersect.
    pub fn intersection(&self, other: Rect) -> Option<Rect> {
        let min_x = self.min_x().max(other.min_x());
        let min_y = self.min_y().max(other.min_y());
        let max_x = self.max_x().min(other.max_x());
        let max_y = self.max_y().min(other.max_y());
        if max_x < min_x || max_y < min_y {
            return None;
        }
        Some(Rect::from_corners(
            Point::new(min_x, min_y),
            Point::new(max_x, max_y),
        ))
    }

    /// The bounding rectangle of both. An empty rectangle unions to the other.
    pub fn union(&self, other: Rect) -> Rect {
        if self.is_empty() {
            return other;
        }
        if other.is_empty() {
            return *self;
        }
        Rect::from_corners(
            Point::new(
                self.min_x().min(other.min_x()),
                self.min_y().min(other.min_y()),
            ),
            Point::new(
                self.max_x().max(other.max_x()),
                self.max_y().max(other.max_y()),
            ),
        )
    }

    /// The bounding rectangle of all rects, or `None` for no input.
    pub fn bounding_rect<I>(rects: I) -> Option<Rect>
    where
        I: IntoIterator<Item = Rect>,
    {
        rects.into_iter().reduce(|a, b| a.union(b))
    }

    /// Grows by `by` on every side. Degenerate rectangles inflate into proper
    /// ones (a zero-length segment plus thickness t becomes a 2t x 2t rect).
    pub fn inflate(&self, by: Fixed) -> Rect {
        Rect {
            origin: Point::new(self.min_x() - by, self.min_y() - by),
            size: Size::new(self.size.w + by + by, self.size.h + by + by),
        }
    }

    /// Moves by `dx, dy`.
    pub fn translate(&self, dx: Fixed, dy: Fixed) -> Rect {
        Rect {
            origin: self.origin.translate(dx, dy),
            size: self.size,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PX: i64 = UNITS_PER_PIXEL;

    #[test]
    fn from_f64_rejects_non_finite_and_out_of_range() {
        assert_eq!(Fixed::from_f64(1.5), Some(Fixed::from_raw(PX + PX / 2)));
        assert_eq!(Fixed::from_f64(-0.125), Some(Fixed::from_raw(-2)));
        assert_eq!(Fixed::from_f64(f64::NAN), None);
        assert_eq!(Fixed::from_f64(f64::INFINITY), None);
        assert_eq!(
            Fixed::from_f64(MAX_COORD_LOGICAL),
            Some(Fixed::from_raw(1 << 47))
        );
        assert_eq!(Fixed::from_f64(MAX_COORD_LOGICAL * 2.0), None);
    }

    #[test]
    fn arithmetic_saturates() {
        let big = Fixed::from_raw(i64::MAX);
        assert_eq!(big + Fixed::from_raw(10), big);
        assert_eq!(big * 2, big);
        assert_eq!(Fixed::ZERO - big, -big);
    }

    #[test]
    fn abs_saturates_on_i64_min() {
        assert_eq!(Fixed::from_raw(i64::MIN).abs(), Fixed::from_raw(i64::MAX));
        assert_eq!(Fixed::from_raw(-42).abs(), Fixed::from_raw(42));
        assert_eq!(Fixed::from_raw(42).abs(), Fixed::from_raw(42));
        assert_eq!(Fixed::ZERO.abs(), Fixed::ZERO);
    }

    #[test]
    fn rect_geometry() {
        const ZERO_SIZE: Rect = Rect {
            origin: Point::ORIGIN,
            size: Size {
                w: Fixed::ZERO,
                h: Fixed::ZERO,
            },
        };
        let r = Rect::from_corners(
            Point::new(Fixed::from_raw(16), Fixed::from_raw(32)),
            Point::new(Fixed::from_raw(48), Fixed::from_raw(64)),
        );
        assert_eq!(r.width(), Fixed::from_raw(32));
        assert_eq!(r.height(), Fixed::from_raw(32));
        assert_eq!(
            r.center(),
            Point::new(Fixed::from_raw(32), Fixed::from_raw(48))
        );
        assert!(r.contains_point(Point::new(Fixed::from_raw(16), Fixed::from_raw(32))));
        assert!(!r.contains_point(Point::new(Fixed::from_raw(80), Fixed::from_raw(48))));
        let touching = Rect::new(
            Point::new(Fixed::from_raw(48), Fixed::from_raw(32)),
            Size::new(Fixed::ONE, Fixed::ONE),
        );
        assert!(r.intersects(touching));
        assert!(!ZERO_SIZE.intersects(r));
        assert_eq!(
            r.intersection(touching).map(|i| i.min_x()),
            Some(Fixed::from_raw(48))
        );
    }

    #[test]
    fn spanning_segment_covers_diagonal() {
        let r = Rect::spanning_segment(
            Point::new(Fixed::ZERO, Fixed::ZERO),
            Point::new(Fixed::from_raw(32), Fixed::from_raw(64)),
            Fixed::from_raw(8),
        );
        assert_eq!(r.min_x(), Fixed::from_raw(-8));
        assert_eq!(r.max_y(), Fixed::from_raw(72));
    }

    #[test]
    fn inflate_expands_degenerate_rects() {
        let p = Rect::from_corners(Point::ORIGIN, Point::ORIGIN);
        let r = p.inflate(Fixed::from_raw(16));
        assert_eq!(r.min_x(), Fixed::from_raw(-16));
        assert_eq!(r.max_y(), Fixed::from_raw(16));
        // A y-aligned port pair yields a zero-height corridor that must still
        // inflate into a proper search area.
        let line = Rect::from_corners(
            Point::new(Fixed::ZERO, Fixed::ONE),
            Point::new(Fixed::from_raw(64), Fixed::ONE),
        );
        let grown = line.inflate(Fixed::from_raw(8));
        assert!(grown.contains_point(Point::new(Fixed::from_raw(32), Fixed::from_raw(9))));
        assert!(!grown.contains_point(Point::new(Fixed::from_raw(32), Fixed::from_raw(-9))));
    }
}
