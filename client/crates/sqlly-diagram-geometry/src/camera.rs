//! Camera: world <-> viewport transforms in DPI-independent logical pixels.
//!
//! `pan` is the world-space position of the viewport's top-left corner; `zoom`
//! scales world units to logical pixels. Nothing here touches device pixels —
//! the renderer multiplies by the device pixel ratio when presenting.

use crate::fixed::{Fixed, MAX_COORD_LOGICAL, Point, Rect, Size};

/// Lower zoom clamp.
pub const MIN_ZOOM: f64 = 0.05;
/// Upper zoom clamp.
pub const MAX_ZOOM: f64 = 4.0;

/// A position in viewport space, in logical pixels. Fractional because the zoom
/// factor is a float.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct ScreenPos {
    /// Horizontal, from the viewport's left edge.
    pub x: f64,
    /// Vertical, from the viewport's top edge.
    pub y: f64,
}

impl ScreenPos {
    /// Builds a viewport position.
    pub const fn new(x: f64, y: f64) -> Self {
        ScreenPos { x, y }
    }
}

/// World-to-viewport transform. Copyable; cameras are values, not shared state.
///
/// # Pan conventions
///
/// `pan` stores the world coordinate shown at the viewport's top-left corner,
/// so `screen = (world - pan) * zoom` and `world = pan + screen / zoom`. Pan is
/// fixed point (1/16 logical px); zoom is a float, so `screen_to_world` snaps
/// to the 1/16 px grid and saturates at the coordinate bounds.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Camera {
    /// World position of the viewport's top-left corner.
    pub pan: Point,
    /// World-to-logical-pixel scale, always clamped to [`MIN_ZOOM`]..=[`MAX_ZOOM`].
    pub zoom: f64,
}

impl Default for Camera {
    fn default() -> Self {
        Camera {
            pan: Point::ORIGIN,
            zoom: 1.0,
        }
    }
}

/// Clamps a zoom factor. `NaN` yields `MIN_ZOOM`; infinities clamp to the
/// respective bound.
pub fn clamp_zoom(zoom: f64) -> f64 {
    if zoom.is_nan() {
        return MIN_ZOOM;
    }
    zoom.clamp(MIN_ZOOM, MAX_ZOOM)
}

impl Camera {
    /// Builds a camera with a clamped zoom.
    pub fn new(pan: Point, zoom: f64) -> Self {
        Camera {
            pan,
            zoom: clamp_zoom(zoom),
        }
    }

    /// Camera at the origin with a clamped zoom.
    pub fn with_zoom(zoom: f64) -> Self {
        Camera::new(Point::ORIGIN, zoom)
    }

    /// Converts a world point to viewport logical pixels.
    pub fn world_to_screen(&self, p: Point) -> ScreenPos {
        let (wx, wy) = p.as_f64();
        let (px, py) = self.pan.as_f64();
        ScreenPos::new((wx - px) * self.zoom, (wy - py) * self.zoom)
    }

    /// Converts a viewport position to world coordinates, snapping to the
    /// 1/16 px grid and saturating at the coordinate bounds.
    pub fn screen_to_world(&self, s: ScreenPos) -> Point {
        let (px, py) = self.pan.as_f64();
        saturate_point(px + s.x / self.zoom, py + s.y / self.zoom)
    }

    /// Zooms by `factor` keeping the world point under `screen` fixed
    /// (pointer-centric). A non-finite `factor` returns the camera unchanged.
    pub fn zoom_at(&self, screen: ScreenPos, factor: f64) -> Camera {
        if !factor.is_finite() {
            return *self;
        }
        self.zoom_to(screen, self.zoom * factor)
    }

    /// Sets an absolute zoom keeping the world point under `screen` fixed.
    pub fn zoom_to(&self, screen: ScreenPos, zoom: f64) -> Camera {
        let new_zoom = clamp_zoom(zoom);
        let (wx, wy) = self.world_at_f64(screen);
        Camera {
            pan: saturate_point(wx - screen.x / new_zoom, wy - screen.y / new_zoom),
            zoom: new_zoom,
        }
    }

    /// Produces a camera fitting `content` inside `viewport` with `padding`
    /// logical pixels on every side, content centered. Used for fit-all and
    /// fit-selection (they differ only in the rect passed). Degenerate content
    /// or a zero/negative padded viewport resets to 1:1 centered on the content.
    pub fn fit(&self, content: Rect, viewport: Size, padding: Fixed) -> Camera {
        let pad2 = padding + padding;
        let vw = viewport.w - pad2;
        let vh = viewport.h - pad2;
        let zoom = if content.is_empty() || vw <= Fixed::ZERO || vh <= Fixed::ZERO {
            1.0
        } else {
            let zx = vw.to_f64() / content.width().to_f64();
            let zy = vh.to_f64() / content.height().to_f64();
            clamp_zoom(zx.min(zy))
        };
        let (cx, cy) = if content.is_empty() {
            (0.0, 0.0)
        } else {
            content.center().as_f64()
        };
        Camera {
            pan: saturate_point(
                cx - viewport.w.to_f64() / 2.0 / zoom,
                cy - viewport.h.to_f64() / 2.0 / zoom,
            ),
            zoom,
        }
    }

    /// World point under `screen`, as floats (no snapping) for zoom anchoring.
    fn world_at_f64(&self, s: ScreenPos) -> (f64, f64) {
        let (px, py) = self.pan.as_f64();
        (px + s.x / self.zoom, py + s.y / self.zoom)
    }
}

/// Converts logical-pixel floats to `Point`, saturating non-finite and
/// out-of-range values at the coordinate bounds instead of failing.
fn saturate_point(x: f64, y: f64) -> Point {
    let clamp = |v: f64| -> Fixed {
        if !v.is_finite() {
            return Fixed::from_f64(v.signum() * MAX_COORD_LOGICAL).unwrap_or(Fixed::ZERO);
        }
        Fixed::from_f64(v.clamp(-MAX_COORD_LOGICAL, MAX_COORD_LOGICAL)).unwrap_or(Fixed::ZERO)
    };
    Point::new(clamp(x), clamp(y))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixed::UNITS_PER_PIXEL;

    const PX: i64 = UNITS_PER_PIXEL;

    #[test]
    fn zoom_clamps() {
        assert_eq!(clamp_zoom(0.001), MIN_ZOOM);
        assert_eq!(clamp_zoom(100.0), MAX_ZOOM);
        assert_eq!(clamp_zoom(2.0), 2.0);
        assert_eq!(clamp_zoom(f64::NAN), MIN_ZOOM);
        assert_eq!(clamp_zoom(f64::INFINITY), MAX_ZOOM);
    }

    #[test]
    fn round_trip() {
        let cam = Camera::new(
            Point::new(Fixed::from_raw(10 * PX), Fixed::from_raw(20 * PX)),
            2.0,
        );
        let world = Point::new(Fixed::from_raw(35 * PX), Fixed::from_raw(-5 * PX));
        let screen = cam.world_to_screen(world);
        assert_eq!(cam.screen_to_world(screen), world);
    }

    #[test]
    fn pointer_centric_zoom_keeps_anchor() {
        let cam = Camera::default();
        let screen = ScreenPos::new(150.0, 250.0);
        let world_before = cam.screen_to_world(screen);
        let zoomed = cam.zoom_at(screen, 2.0);
        assert_eq!(zoomed.zoom, 2.0);
        assert_eq!(zoomed.screen_to_world(screen), world_before);
    }

    #[test]
    fn fit_centers_content() {
        let content = Rect::from_corners(
            Point::ORIGIN,
            Point::new(Fixed::from_raw(100 * PX), Fixed::from_raw(50 * PX)),
        );
        let viewport = Size::new(Fixed::from_raw(200 * PX), Fixed::from_raw(200 * PX));
        let cam = Camera::default().fit(content, viewport, Fixed::ZERO);
        assert_eq!(cam.zoom, 2.0);
        // Content center (50, 25) maps to viewport center (100, 100).
        let c = cam.world_to_screen(content.center());
        assert_eq!((c.x, c.y), (100.0, 100.0));
    }

    #[test]
    fn fit_respects_padding() {
        let content = Rect::from_corners(
            Point::ORIGIN,
            Point::new(Fixed::from_raw(100 * PX), Fixed::from_raw(100 * PX)),
        );
        let viewport = Size::new(Fixed::from_raw(120 * PX), Fixed::from_raw(300 * PX));
        let cam = Camera::default().fit(content, viewport, Fixed::from_raw(10 * PX));
        // (120 - 20) / 100 = 1.0
        assert_eq!(cam.zoom, 1.0);
        let c = cam.world_to_screen(content.center());
        assert_eq!((c.x, c.y), (60.0, 150.0));
    }

    #[test]
    fn degenerate_fit_resets() {
        let viewport = Size::new(Fixed::from_raw(200 * PX), Fixed::from_raw(200 * PX));
        let cam = Camera::with_zoom(3.0).fit(Rect::default(), viewport, Fixed::ZERO);
        assert_eq!(cam.zoom, 1.0);
    }

    #[test]
    fn screen_to_world_saturates() {
        let cam = Camera::with_zoom(MIN_ZOOM);
        let p = cam.screen_to_world(ScreenPos::new(f64::MAX, 0.0));
        assert_eq!(p.x.to_f64(), MAX_COORD_LOGICAL);
    }
}
