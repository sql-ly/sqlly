//! Pure, deterministic minimap coordinate transforms shared by GPUI and web
//! renderers (Spec §9).
//!
//! All functions take world geometry ([`Point`], [`Rect`], [`Size`]) and a
//! minimap screen rectangle ([`ScreenRect`]) and compute an aspect-preserving,
//! centered fit inside the padded minimap frame.

use sqlly_diagram_geometry::{Camera, Fixed, MAX_COORD_LOGICAL, Point, Rect, ScreenPos, Size};

use crate::draw::Rect as ScreenRect;

/// Uniform, aspect-preserving transform from world coordinates into a minimap
/// frame in logical screen pixels.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct MinimapTransform {
    /// World-space bounding box mapped into the minimap.
    pub content: Rect,
    /// Minimap frame in logical screen pixels.
    pub frame: ScreenRect,
    /// Uniform scale factor (minimap logical px per world logical px).
    pub scale: f64,
    /// Screen position where `content.origin` maps (centered inside the padded
    /// frame).
    pub offset: (f64, f64),
}

impl MinimapTransform {
    /// Maps a world-space point into minimap screen coordinates.
    pub fn world_to_screen(&self, world: Point) -> ScreenPos {
        let (wx, wy) = world.as_f64();
        let (cx, cy) = self.content.origin.as_f64();
        ScreenPos::new(
            self.offset.0 + (wx - cx) * self.scale,
            self.offset.1 + (wy - cy) * self.scale,
        )
    }

    /// Maps a world-space rectangle into minimap screen coordinates.
    pub fn world_rect_to_screen(&self, world_rect: Rect) -> ScreenRect {
        let top_left = self.world_to_screen(world_rect.origin);
        let bottom_right = self.world_to_screen(Point::new(world_rect.max_x(), world_rect.max_y()));
        ScreenRect::new(
            top_left.x,
            top_left.y,
            bottom_right.x - top_left.x,
            bottom_right.y - top_left.y,
        )
    }

    /// Maps a minimap screen position back to world coordinates, snapped to the
    /// 1/16 px fixed-point grid and saturated to the world bounds.
    pub fn screen_to_world(&self, screen: ScreenPos) -> Point {
        let (cx, cy) = self.content.origin.as_f64();
        let wx = cx + (screen.x - self.offset.0) / self.scale;
        let wy = cy + (screen.y - self.offset.1) / self.scale;
        saturate_point(wx, wy)
    }
}

/// Computes the aspect-preserving transform that fits `content` inside `frame`
/// with `padding` logical pixels on every side.
///
/// Returns `None` when `content` is empty, `padding` is non-finite or negative,
/// or the padded inner frame has non-positive width or height.
pub fn minimap_transform(
    content: Rect,
    frame: ScreenRect,
    padding: f64,
) -> Option<MinimapTransform> {
    if content.is_empty()
        || !padding.is_finite()
        || padding < 0.0
        || !frame.x.is_finite()
        || !frame.y.is_finite()
        || !frame.w.is_finite()
        || !frame.h.is_finite()
    {
        return None;
    }
    let inner_w = frame.w - 2.0 * padding;
    let inner_h = frame.h - 2.0 * padding;
    if inner_w <= 0.0 || inner_h <= 0.0 {
        return None;
    }
    let cw = content.width().to_f64();
    let ch = content.height().to_f64();
    if cw <= 0.0 || ch <= 0.0 {
        return None;
    }
    let scale = (inner_w / cw).min(inner_h / ch);
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let drawn_w = cw * scale;
    let drawn_h = ch * scale;
    let offset = (
        frame.x + padding + (inner_w - drawn_w) * 0.5,
        frame.y + padding + (inner_h - drawn_h) * 0.5,
    );
    Some(MinimapTransform {
        content,
        frame,
        scale,
        offset,
    })
}

/// Projects a world-space point into minimap screen coordinates.
pub fn minimap_world_to_screen(
    world: Point,
    content: Rect,
    minimap: ScreenRect,
    padding: f64,
) -> Option<ScreenPos> {
    Some(minimap_transform(content, minimap, padding)?.world_to_screen(world))
}

/// Projects a world-space rectangle (for example a card or area) into minimap
/// screen coordinates.
pub fn minimap_world_rect_to_screen(
    world_rect: Rect,
    content: Rect,
    minimap: ScreenRect,
    padding: f64,
) -> Option<ScreenRect> {
    Some(minimap_transform(content, minimap, padding)?.world_rect_to_screen(world_rect))
}

/// Projects a minimap screen point back into world coordinates.
pub fn minimap_screen_to_world(
    screen: ScreenPos,
    content: Rect,
    minimap: ScreenRect,
    padding: f64,
) -> Option<Point> {
    if !screen.x.is_finite() || !screen.y.is_finite() {
        return None;
    }
    Some(minimap_transform(content, minimap, padding)?.screen_to_world(screen))
}

/// Computes the camera that centers `viewport` on the world point corresponding
/// to a minimap click at `click`, keeping `camera.zoom` unchanged.
///
/// Returns `None` when the minimap transform is degenerate, `click` has
/// non-finite coordinates, or `viewport` is empty.
pub fn minimap_click_to_camera(
    click: ScreenPos,
    content: Rect,
    minimap: ScreenRect,
    padding: f64,
    camera: Camera,
    viewport: Size,
) -> Option<Camera> {
    if viewport.is_empty() {
        return None;
    }
    let world_center = minimap_screen_to_world(click, content, minimap, padding)?;
    let zoom = camera.zoom.max(f64::MIN_POSITIVE);
    let (wx, wy) = world_center.as_f64();
    let pan = saturate_point(
        wx - viewport.w.to_f64() / (2.0 * zoom),
        wy - viewport.h.to_f64() / (2.0 * zoom),
    );
    Some(Camera::new(pan, camera.zoom))
}

/// Projects the camera's current viewport rectangle (without culling margin)
/// into minimap screen coordinates so hosts can draw the viewport indicator.
pub fn minimap_viewport_rect(
    camera: &Camera,
    viewport: Size,
    content: Rect,
    minimap: ScreenRect,
    padding: f64,
) -> Option<ScreenRect> {
    if viewport.is_empty() {
        return None;
    }
    let top_left = camera.screen_to_world(ScreenPos::new(0.0, 0.0));
    let bottom_right =
        camera.screen_to_world(ScreenPos::new(viewport.w.to_f64(), viewport.h.to_f64()));
    let world_viewport = Rect::from_corners(top_left, bottom_right);
    minimap_world_rect_to_screen(world_viewport, content, minimap, padding)
}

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
    use crate::testfix::fx;

    fn world_rect(x: f64, y: f64, w: f64, h: f64) -> Rect {
        Rect::new(Point::new(fx(x), fx(y)), Size::new(fx(w), fx(h)))
    }

    #[test]
    fn world_to_screen_preserves_aspect_and_centers_in_padded_frame() {
        // Content is 400x200 (2:1) at (100, 50).
        // Minimap is 220x220 at (10, 20) with 10px padding -> inner 200x200.
        // Scale is min(200/400, 200/200) = 0.5 -> drawn size 200x100, vertically centered.
        let content = world_rect(100.0, 50.0, 400.0, 200.0);
        let frame = ScreenRect::new(10.0, 20.0, 220.0, 220.0);
        let padding = 10.0;

        let tf = minimap_transform(content, frame, padding).expect("valid transform");
        assert!((tf.scale - 0.5).abs() < 1e-12);
        // offset.x = 10 + 10 + 0 = 20; offset.y = 20 + 10 + (200 - 100)/2 = 80.
        assert!((tf.offset.0 - 20.0).abs() < 1e-12);
        assert!((tf.offset.1 - 80.0).abs() < 1e-12);

        let tl = minimap_world_to_screen(content.origin, content, frame, padding).unwrap();
        assert!((tl.x - 20.0).abs() < 1e-12);
        assert!((tl.y - 80.0).abs() < 1e-12);

        let center = minimap_world_to_screen(content.center(), content, frame, padding).unwrap();
        assert!((center.x - 120.0).abs() < 1e-12);
        assert!((center.y - 130.0).abs() < 1e-12);

        let br = minimap_world_to_screen(
            Point::new(content.max_x(), content.max_y()),
            content,
            frame,
            padding,
        )
        .unwrap();
        assert!((br.x - 220.0).abs() < 1e-12);
        assert!((br.y - 180.0).abs() < 1e-12);
    }

    #[test]
    fn world_screen_roundtrip_is_exact_on_grid_points() {
        let content = world_rect(-200.0, -100.0, 800.0, 400.0);
        let frame = ScreenRect::new(0.0, 0.0, 200.0, 120.0);
        let padding = 10.0;
        let sample = Point::new(fx(125.0), fx(75.0));

        let screen = minimap_world_to_screen(sample, content, frame, padding).unwrap();
        let back = minimap_screen_to_world(screen, content, frame, padding).unwrap();
        assert_eq!(back, sample);
    }

    #[test]
    fn click_to_camera_centers_viewport_and_preserves_zoom() {
        let content = world_rect(0.0, 0.0, 1000.0, 1000.0);
        let frame = ScreenRect::new(0.0, 0.0, 220.0, 220.0);
        let padding = 10.0;
        // Scale is 200 / 1000 = 0.2; world (500, 300) maps to minimap (110, 70).
        let click =
            minimap_world_to_screen(Point::new(fx(500.0), fx(300.0)), content, frame, padding)
                .unwrap();
        let viewport = Size::new(fx(800.0), fx(600.0));
        let camera = Camera::new(Point::ORIGIN, 2.0);

        let next =
            minimap_click_to_camera(click, content, frame, padding, camera, viewport).unwrap();
        assert_eq!(next.zoom, 2.0, "zoom must stay unchanged");
        // At zoom 2.0, an 800x600 viewport spans 400x300 world px -> pan = (500-200, 300-150).
        assert_eq!(next.pan, Point::new(fx(300.0), fx(150.0)));
        // The clicked world point must sit at the viewport center.
        let center_on_screen = next.world_to_screen(Point::new(fx(500.0), fx(300.0)));
        assert!((center_on_screen.x - 400.0).abs() < 1e-9);
        assert!((center_on_screen.y - 300.0).abs() < 1e-9);

        // And the projected viewport indicator rect should be centered on `click`.
        let vp_rect = minimap_viewport_rect(&next, viewport, content, frame, padding).unwrap();
        assert!(((vp_rect.x + vp_rect.w * 0.5) - click.x).abs() < 1e-9);
        assert!(((vp_rect.y + vp_rect.h * 0.5) - click.y).abs() < 1e-9);
        assert!((vp_rect.w - 400.0 * 0.2).abs() < 1e-9);
        assert!((vp_rect.h - 300.0 * 0.2).abs() < 1e-9);
    }

    #[test]
    fn degenerate_inputs_return_none() {
        let valid_content = world_rect(0.0, 0.0, 100.0, 100.0);
        let valid_frame = ScreenRect::new(0.0, 0.0, 100.0, 100.0);

        assert!(minimap_transform(Rect::default(), valid_frame, 4.0).is_none());
        assert!(minimap_transform(valid_content, valid_frame, 50.0).is_none());
        assert!(minimap_transform(valid_content, valid_frame, -1.0).is_none());
        assert!(minimap_transform(valid_content, valid_frame, f64::NAN).is_none());
        assert!(
            minimap_screen_to_world(
                ScreenPos::new(f64::NAN, 10.0),
                valid_content,
                valid_frame,
                4.0
            )
            .is_none()
        );
        assert!(
            minimap_click_to_camera(
                ScreenPos::new(50.0, 50.0),
                valid_content,
                valid_frame,
                4.0,
                Camera::default(),
                Size::ZERO,
            )
            .is_none()
        );
    }
}
