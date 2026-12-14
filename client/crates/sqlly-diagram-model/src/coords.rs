//! Fixed-point canvas geometry.
//!
//! Serialized diagram state never carries floating point: every coordinate is
//! a signed fixed-point number with 1/16 logical-pixel resolution stored in an
//! `i64`. Rendering converts back to `f64` at the edge. This keeps the
//! canonical hash byte-identical across platforms and lets JSON carry the
//! values as exact decimal strings (no binary-float round-trip loss).
//!
//! The representable range is ±2^43 logical pixels (±2^47 units) — far beyond
//! any canvas, yet safely inside `i64` even after the ×16 scaling, and small
//! enough that f64 rendering math stays exact for integer-valued coordinates.

use std::fmt;
use std::str::FromStr;

use serde::de::{Deserializer, Visitor};
use serde::ser::Serializer;

/// Signed fixed-point coordinate in 1/16 logical-pixel units.
///
/// The tuple field is public so callers can do raw unit arithmetic; prefer
/// [`LogicalPx::from_f64`] at boundaries, which rejects non-finite and
/// out-of-range input instead of silently wrapping.
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Debug, Default)]
pub struct LogicalPx(pub i64);

impl LogicalPx {
    /// Fixed-point units per logical pixel.
    pub const UNITS_PER_LOGICAL_PX: i64 = 16;
    /// Largest magnitude accepted by [`LogicalPx::from_f64`], in logical pixels (2^43).
    pub const MAX_LOGICAL_PX: i64 = 1_i64 << 43;
    /// Largest magnitude accepted for the raw unit field (2^47).
    pub const MAX_UNITS: i64 = Self::MAX_LOGICAL_PX * Self::UNITS_PER_LOGICAL_PX;

    /// Converts a logical-pixel value to fixed point.
    ///
    /// Returns `None` for non-finite input and for magnitudes above
    /// 2^43 logical pixels. Values are rounded to the nearest sixteenth
    /// (halves away from zero); every sixteenth is exact in binary floating
    /// point, so the rounding is stable across platforms.
    #[must_use]
    pub fn from_f64(value: f64) -> Option<Self> {
        if !value.is_finite() || value.abs() > Self::MAX_LOGICAL_PX as f64 {
            return None;
        }
        let units = (value * Self::UNITS_PER_LOGICAL_PX as f64).round();
        // The bounds above keep `units` within ±2^47, so the cast cannot saturate.
        Some(Self(units as i64))
    }

    /// True when raw units are inside the representable range. Hand-built
    /// documents (the unit field is public) are checked by validation with
    /// this predicate.
    #[must_use]
    pub const fn units_in_range(units: i64) -> bool {
        units <= Self::MAX_UNITS && units >= -Self::MAX_UNITS
    }

    /// True when this value's units are inside the representable range.
    #[must_use]
    pub const fn is_in_range(&self) -> bool {
        Self::units_in_range(self.0)
    }

    /// The logical-pixel value for rendering, as `f64`.
    ///
    /// Division by 16 is exact (power of two), so this never introduces error
    /// beyond the cast itself.
    #[must_use]
    pub const fn f64(&self) -> f64 {
        self.0 as f64 / Self::UNITS_PER_LOGICAL_PX as f64
    }

    /// Formats this coordinate into a caller-provided stack buffer with zero
    /// heap allocations.
    #[inline]
    #[must_use]
    pub fn fmt_into_buf<'a>(&self, buf: &'a mut [u8; 32]) -> &'a str {
        const FRAC_SUFFIX: [&str; 16] = [
            "", ".0625", ".125", ".1875", ".25", ".3125", ".375", ".4375", ".5", ".5625", ".625",
            ".6875", ".75", ".8125", ".875", ".9375",
        ];
        let abs = self.0.unsigned_abs();
        let mut whole = abs >> 4;
        let frac = (abs & 0x0f) as usize;
        let suffix = FRAC_SUFFIX[frac].as_bytes();
        let mut pos = buf.len();
        if !suffix.is_empty() {
            pos -= suffix.len();
            buf[pos..pos + suffix.len()].copy_from_slice(suffix);
        }
        if whole == 0 {
            pos -= 1;
            buf[pos] = b'0';
        } else {
            while whole > 0 {
                pos -= 1;
                buf[pos] = b'0' + (whole % 10) as u8;
                whole /= 10;
            }
        }
        if self.0 < 0 {
            pos -= 1;
            buf[pos] = b'-';
        }
        std::str::from_utf8(&buf[pos..]).expect("ASCII decimal digits are valid UTF-8")
    }

    /// Exact decimal text for this coordinate, e.g. `"13.4375"` or `"-0.5"`.
    ///
    /// This is the wire form used by serde and by the interchange JSON: never
    /// more than four fractional digits, no exponent, no precision loss.
    #[must_use]
    pub fn to_decimal_string(&self) -> String {
        let mut buf = [0_u8; 32];
        self.fmt_into_buf(&mut buf).to_owned()
    }
}

impl fmt::Display for LogicalPx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut buf = [0_u8; 32];
        f.write_str(self.fmt_into_buf(&mut buf))
    }
}

/// Errors from parsing a fixed-point coordinate from text.
#[derive(Copy, Clone, PartialEq, Eq, Debug, thiserror::Error)]
pub enum ParseLogicalPxError {
    /// The input was empty or whitespace.
    #[error("coordinate text is empty")]
    Empty,
    /// The input contained characters other than a sign and decimal digits.
    #[error("coordinate text contains invalid characters")]
    InvalidCharacters,
    /// More than four fractional digits — finer than the 1/16 px grid.
    #[error("coordinate has more than four fractional digits; the fixed-point grid is 1/16 px")]
    TooPrecise,
    /// The value (after scaling) does not fit the representable range.
    #[error("coordinate is outside the representable range of ±{max} logical pixels")]
    OutOfRange {
        /// The inclusive magnitude limit in logical pixels.
        max: i64,
    },
}

impl FromStr for LogicalPx {
    type Err = ParseLogicalPxError;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(ParseLogicalPxError::Empty);
        }
        let (negative, digits) = match trimmed.as_bytes()[0] {
            b'-' => (true, &trimmed[1..]),
            b'+' => (false, &trimmed[1..]),
            _ => (false, trimmed),
        };
        let (whole_text, frac_text) = match digits.split_once('.') {
            Some((w, frac)) => (w, frac),
            None => (digits, ""),
        };
        // A dot must introduce a fraction: "12." is malformed, not "12".
        if digits.contains('.') && frac_text.is_empty() {
            return Err(ParseLogicalPxError::InvalidCharacters);
        }
        if whole_text.is_empty()
            || !whole_text.bytes().all(|b| b.is_ascii_digit())
            || (!frac_text.is_empty() && !frac_text.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err(ParseLogicalPxError::InvalidCharacters);
        }
        if frac_text.len() > 4 {
            return Err(ParseLogicalPxError::TooPrecise);
        }
        let whole: i128 = whole_text
            .parse()
            .map_err(|_| ParseLogicalPxError::OutOfRange {
                max: Self::MAX_LOGICAL_PX,
            })?;
        // Fractional digits are interpreted at their decimal position, then
        // rounded to the nearest sixteenth (half up on the magnitude).
        let mut frac_scaled: i128 = 0;
        for (position, digit) in frac_text.bytes().enumerate() {
            let digit = i128::from(digit - b'0');
            let weight = 10_i128.pow(4 - position as u32 - 1);
            frac_scaled += digit * weight * Self::UNITS_PER_LOGICAL_PX as i128;
        }
        frac_scaled = (frac_scaled + 5000) / 10000;
        let units = whole * i128::from(Self::UNITS_PER_LOGICAL_PX) + frac_scaled;
        let units = if negative { -units } else { units };
        if units > i128::from(Self::MAX_UNITS) || units < -i128::from(Self::MAX_UNITS) {
            return Err(ParseLogicalPxError::OutOfRange {
                max: Self::MAX_LOGICAL_PX,
            });
        }
        Ok(Self(units as i64))
    }
}

impl serde::Serialize for LogicalPx {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Decimal strings, not JSON numbers: no binary-float ambiguity, and
        // other-language parsers see the exact fixed-point value.
        let mut buf = [0_u8; 32];
        serializer.serialize_str(self.fmt_into_buf(&mut buf))
    }
}

impl<'de> serde::Deserialize<'de> for LogicalPx {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct LogicalPxVisitor;

        impl Visitor<'_> for LogicalPxVisitor {
            type Value = LogicalPx;

            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a decimal string or number in logical pixels")
            }

            fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse::<LogicalPx>()
                    .map_err(|e| E::custom(format_args!("{e}")))
            }

            // Numbers are accepted for tolerance with hand-edited files and
            // are interpreted as logical pixels, rounding to the grid. The
            // canonical writer always emits strings.
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<Self::Value, E> {
                LogicalPx::from_f64(v as f64)
                    .ok_or_else(|| E::custom(format_args!("coordinate {v} out of range")))
            }

            fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<Self::Value, E> {
                let v = v as f64;
                LogicalPx::from_f64(v)
                    .ok_or_else(|| E::custom(format_args!("coordinate {v} out of range")))
            }

            fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<Self::Value, E> {
                LogicalPx::from_f64(v)
                    .ok_or_else(|| E::custom(format_args!("coordinate {v} out of range")))
            }
        }

        deserializer.deserialize_any(LogicalPxVisitor)
    }
}

/// A point on the canvas, in logical pixels.
#[derive(
    Copy,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Debug,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct Point {
    /// Horizontal position.
    pub x: LogicalPx,
    /// Vertical position (grows downward, matching canvas conventions).
    pub y: LogicalPx,
}

impl Point {
    /// The canvas origin.
    pub const ORIGIN: Self = Self {
        x: LogicalPx(0),
        y: LogicalPx(0),
    };

    /// Builds a point from fixed-point parts.
    #[must_use]
    pub const fn new(x: LogicalPx, y: LogicalPx) -> Self {
        Self { x, y }
    }

    /// Builds a point from logical-pixel floats, rejecting non-finite and
    /// out-of-range values (`None`).
    #[must_use]
    pub fn from_f64s(x: f64, y: f64) -> Option<Self> {
        Some(Self {
            x: LogicalPx::from_f64(x)?,
            y: LogicalPx::from_f64(y)?,
        })
    }
}

impl fmt::Display for Point {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "({}, {})", self.x, self.y)
    }
}

/// A width/height extent in logical pixels.
#[derive(
    Copy,
    Clone,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Debug,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct Size {
    /// Width.
    pub w: LogicalPx,
    /// Height.
    pub h: LogicalPx,
}

impl Size {
    /// Builds a size from fixed-point parts.
    #[must_use]
    pub const fn new(w: LogicalPx, h: LogicalPx) -> Self {
        Self { w, h }
    }

    /// Builds a size from logical-pixel floats, rejecting non-finite and
    /// out-of-range values (`None`).
    #[must_use]
    pub fn from_f64s(w: f64, h: f64) -> Option<Self> {
        Some(Self {
            w: LogicalPx::from_f64(w)?,
            h: LogicalPx::from_f64(h)?,
        })
    }

    /// True when either dimension is zero or negative. Validation reports
    /// negative sizes; zero is tolerated for collapsed/unsized cards.
    #[must_use]
    pub fn is_degenerate(&self) -> bool {
        self.w.0 <= 0 || self.h.0 <= 0
    }
}

impl fmt::Display for Size {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}x{}", self.w, self.h)
    }
}

/// An axis-aligned rectangle: an origin point plus a size.
#[derive(
    Copy, Clone, PartialEq, Eq, Hash, Debug, Default, serde::Serialize, serde::Deserialize,
)]
pub struct Rect {
    /// Top-left corner.
    pub origin: Point,
    /// Extent.
    pub size: Size,
}

impl Rect {
    /// Builds a rectangle from origin and size.
    #[must_use]
    pub const fn new(origin: Point, size: Size) -> Self {
        Self { origin, size }
    }

    /// Builds a rectangle from logical-pixel floats, rejecting non-finite and
    /// out-of-range values (`None`).
    #[must_use]
    pub fn from_f64s(x: f64, y: f64, w: f64, h: f64) -> Option<Self> {
        Some(Self {
            origin: Point::from_f64s(x, y)?,
            size: Size::from_f64s(w, h)?,
        })
    }

    /// Right edge. Saturates instead of overflowing on absurd raw values.
    #[must_use]
    pub fn right(&self) -> LogicalPx {
        LogicalPx(self.origin.x.0.saturating_add(self.size.w.0))
    }

    /// Bottom edge. Saturates instead of overflowing on absurd raw values.
    #[must_use]
    pub fn bottom(&self) -> LogicalPx {
        LogicalPx(self.origin.y.0.saturating_add(self.size.h.0))
    }

    /// True when `point` is inside the half-open rectangle
    /// `[origin, origin + size)`. Degenerate rectangles contain nothing.
    #[must_use]
    pub fn contains(&self, point: Point) -> bool {
        if self.size.is_degenerate() {
            return false;
        }
        point.x.0 >= self.origin.x.0
            && point.x.0 < self.right().0
            && point.y.0 >= self.origin.y.0
            && point.y.0 < self.bottom().0
    }

    /// The smallest rectangle covering both inputs. Degenerate inputs
    /// (negative size) may produce an unexpected box; validation rejects
    /// those before layout code runs.
    #[must_use]
    pub fn bounding_box(a: &Rect, b: &Rect) -> Rect {
        let x0 = a.origin.x.0.min(b.origin.x.0);
        let y0 = a.origin.y.0.min(b.origin.y.0);
        let x1 = a.right().0.max(b.right().0);
        let y1 = a.bottom().0.max(b.bottom().0);
        Rect {
            origin: Point::new(LogicalPx(x0), LogicalPx(y0)),
            size: Size::new(
                LogicalPx(x1.saturating_sub(x0)),
                LogicalPx(y1.saturating_sub(y0)),
            ),
        }
    }
}

impl fmt::Display for Rect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}x{}", self.origin, self.size.w, self.size.h)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_f64_round_trips_exact_sixteenths() {
        for &(px, units) in &[(13.5, 216), (0.0625, 1), (-0.25, -4), (0.0, 0), (1.0, 16)] {
            let fixed = LogicalPx::from_f64(px).expect("in range");
            assert_eq!(fixed.0, units, "{px}");
            assert_eq!(fixed.f64(), px);
        }
    }

    #[test]
    fn from_f64_rounds_to_nearest_sixteenth() {
        let fixed = LogicalPx::from_f64(1.3).expect("in range");
        assert_eq!(fixed.0, 21);
        assert_eq!(fixed.f64(), 1.3125);
    }

    #[test]
    fn from_f64_rejects_non_finite_and_overflow() {
        assert!(LogicalPx::from_f64(f64::NAN).is_none());
        assert!(LogicalPx::from_f64(f64::INFINITY).is_none());
        assert!(LogicalPx::from_f64(f64::NEG_INFINITY).is_none());
        assert!(LogicalPx::from_f64(8_796_093_022_209.0).is_none());
        assert!(LogicalPx::from_f64(-8_796_093_022_209.0).is_none());
        assert!(
            LogicalPx::from_f64(8_796_093_022_208.0).is_some(),
            "the boundary value itself is accepted"
        );
    }

    #[test]
    fn decimal_strings_are_exact() {
        for &(units, text) in &[
            (0, "0"),
            (16, "1"),
            (216, "13.5"),
            (215, "13.4375"),
            (1, "0.0625"),
            (8, "0.5"),
            (-8, "-0.5"),
            (-1, "-0.0625"),
            (-0, "0"),
        ] {
            assert_eq!(LogicalPx(units).to_decimal_string(), text, "units {units}");
        }
    }

    #[test]
    fn parse_round_trips_decimal_strings() {
        for text in ["0", "13.5", "-0.5", "13.4375", "0.0625", "-9375.9375"] {
            let parsed: LogicalPx = text.parse().expect("parses");
            assert_eq!(parsed.to_decimal_string(), text, "{text}");
        }
    }

    #[test]
    fn parse_rejects_garbage_and_overflow() {
        assert!("".parse::<LogicalPx>().is_err());
        assert!("abc".parse::<LogicalPx>().is_err());
        assert!("12.".parse::<LogicalPx>().is_err());
        assert!(".5".parse::<LogicalPx>().is_err());
        assert!("1.2.3".parse::<LogicalPx>().is_err());
        assert!(
            "1.00001".parse::<LogicalPx>().is_err(),
            "finer than the 1/16 grid"
        );
        assert!("99999999999999999999999".parse::<LogicalPx>().is_err());
        assert!(
            "1.2.3".parse::<LogicalPx>().unwrap_err() == ParseLogicalPxError::InvalidCharacters
        );
    }

    #[test]
    fn parse_accepts_numbers_and_rounds() {
        assert_eq!("0.3".parse::<LogicalPx>().expect("parses").0, 5);
        assert_eq!("-0.3".parse::<LogicalPx>().expect("parses").0, -5);
    }

    #[test]
    fn serde_uses_decimal_strings() {
        let point = Point::from_f64s(13.4375, -2.0).expect("in range");
        let json = serde_json::to_string(&point).expect("serialize");
        assert_eq!(json, r#"{"x":"13.4375","y":"-2"}"#);
        let back: Point = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(back, point);
    }

    #[test]
    fn serde_accepts_numeric_tolerance_on_input() {
        let point: Point = serde_json::from_str(r#"{"x":13.5,"y":-2}"#).expect("deserialize");
        assert_eq!(point, Point::new(LogicalPx(216), LogicalPx(-32)));
    }

    #[test]
    fn rect_geometry_helpers() {
        let rect = Rect::from_f64s(10.0, 20.0, 30.0, 40.0).expect("in range");
        assert_eq!(rect.right(), LogicalPx(640));
        assert_eq!(rect.bottom(), LogicalPx(960));
        assert!(rect.contains(Point::from_f64s(10.0, 20.0).expect("in range")));
        assert!(
            !rect.contains(Point::from_f64s(40.0, 20.0).expect("in range")),
            "half-open on the right edge"
        );
        assert!(!rect.contains(Point::from_f64s(9.0, 20.0).expect("in range")));
        let other = Rect::from_f64s(100.0, -10.0, 5.0, 5.0).expect("in range");
        assert_eq!(
            Rect::bounding_box(&rect, &other),
            Rect::from_f64s(10.0, -10.0, 95.0, 70.0).expect("in range")
        );
        assert!(
            Rect::new(Point::ORIGIN, Size::from_f64s(0.0, 5.0).expect("in range"))
                .size
                .is_degenerate()
        );
    }

    #[test]
    fn bounding_box_saturates_instead_of_overflowing_on_extreme_raw_values() {
        let min_rect = Rect::new(
            Point::new(LogicalPx(i64::MIN), LogicalPx(i64::MIN)),
            Size::new(LogicalPx(10), LogicalPx(10)),
        );
        let max_rect = Rect::new(
            Point::new(LogicalPx(i64::MAX), LogicalPx(i64::MAX)),
            Size::new(LogicalPx(10), LogicalPx(10)),
        );
        let bbox = Rect::bounding_box(&min_rect, &max_rect);
        assert_eq!(
            bbox.origin,
            Point::new(LogicalPx(i64::MIN), LogicalPx(i64::MIN))
        );
        assert_eq!(
            bbox.size,
            Size::new(LogicalPx(i64::MAX), LogicalPx(i64::MAX))
        );
    }
}
