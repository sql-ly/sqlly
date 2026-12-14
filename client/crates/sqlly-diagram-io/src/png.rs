//! Native PNG rasterization from the deterministic SVG exporter (Spec §2 F19, §10).
//!
//! Gated behind the `png-export` Cargo feature so default builds remain clean
//! on `wasm32-unknown-unknown`. Rasterizes via [`resvg`] at 1x, 2x, or 4x
//! scale and enforces explicit dimension and total-pixel caps before
//! allocating any pixel buffer.

use sqlly_diagram_model::Diagram;

use crate::IoError;
use crate::svg::{PreparedSvg, SvgExportOptions};

/// Default maximum width or height in pixels for PNG export (16,384 px).
pub const DEFAULT_MAX_PNG_DIMENSION: u32 = 16_384;

/// Default maximum total pixel count for PNG export (64,000,000 px ≈ 256 MiB RGBA).
pub const DEFAULT_MAX_PNG_PIXELS: u64 = 64_000_000;

/// Rasterization scale factor for [`export_png`] (Spec §10).
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum PngScale {
    /// 1x logical pixels.
    #[default]
    X1,
    /// 2x HiDPI / Retina scale.
    X2,
    /// 4x high-resolution print/presentation scale.
    X4,
}

impl PngScale {
    /// Integer multiplier for this scale.
    #[must_use]
    pub const fn factor(self) -> u32 {
        match self {
            Self::X1 => 1,
            Self::X2 => 2,
            Self::X4 => 4,
        }
    }
}

/// Options for [`export_png`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PngExportOptions {
    /// Rasterization scale factor (`X1`, `X2`, or `X4`).
    pub scale: PngScale,
    /// Maximum allowed width or height in pixels; larger exports fail with
    /// [`IoError::ImageTooLarge`].
    pub max_dimension: u32,
    /// Maximum allowed total pixels (`width * height`); larger exports fail
    /// with [`IoError::ImageTooLarge`].
    pub max_pixels: u64,
    /// Underlying SVG rendering options (padding, background, selection, etc.).
    pub svg: SvgExportOptions,
}

impl Default for PngExportOptions {
    fn default() -> Self {
        Self {
            scale: PngScale::X1,
            max_dimension: DEFAULT_MAX_PNG_DIMENSION,
            max_pixels: DEFAULT_MAX_PNG_PIXELS,
            svg: SvgExportOptions::default(),
        }
    }
}

/// Renders `diagram` to PNG bytes at the requested scale.
///
/// Fails with [`IoError::ImageTooLarge`] before allocating a pixel buffer if
/// the scaled dimensions exceed `options.max_dimension` or `options.max_pixels`.
/// Layout errors from [`export_svg`] propagate unchanged.
pub fn export_png(diagram: &Diagram, options: &PngExportOptions) -> Result<Vec<u8>, IoError> {
    let prepared = PreparedSvg::prepare(diagram, &options.svg)?;
    let (pre_w, pre_h) = prepared.dimensions();
    if !pre_w.is_finite() || !pre_h.is_finite() || pre_w <= 0.0 || pre_h <= 0.0 {
        return Err(IoError::PngRender {
            message: "diagram has zero drawable area".to_string(),
        });
    }

    let factor = options.scale.factor();
    let pre_width_f = (pre_w * f64::from(factor)).ceil();
    let pre_height_f = (pre_h * f64::from(factor)).ceil();
    if !pre_width_f.is_finite()
        || !pre_height_f.is_finite()
        || pre_width_f <= 0.0
        || pre_height_f <= 0.0
    {
        return Err(IoError::PngRender {
            message: "computed PNG dimensions are not finite".to_string(),
        });
    }
    let pre_width = pre_width_f as u64;
    let pre_height = pre_height_f as u64;
    let pre_pixels = pre_width.saturating_mul(pre_height);
    if pre_width > u64::from(options.max_dimension)
        || pre_height > u64::from(options.max_dimension)
        || pre_pixels > options.max_pixels
    {
        return Err(IoError::ImageTooLarge {
            width: pre_width,
            height: pre_height,
            pixels: pre_pixels,
            max_dimension: options.max_dimension,
            max_pixels: options.max_pixels,
        });
    }

    let svg = prepared.render(diagram, &options.svg);

    let usvg_options = resvg::usvg::Options::default();
    let tree =
        resvg::usvg::Tree::from_str(&svg, &usvg_options).map_err(|err| IoError::PngRender {
            message: format!("SVG parse error: {err}"),
        })?;

    let size = tree.size();
    let base_w = f64::from(size.width());
    let base_h = f64::from(size.height());
    if !base_w.is_finite() || !base_h.is_finite() || base_w <= 0.0 || base_h <= 0.0 {
        return Err(IoError::PngRender {
            message: "diagram has zero drawable area".to_string(),
        });
    }

    let width_f = (base_w * f64::from(factor)).ceil();
    let height_f = (base_h * f64::from(factor)).ceil();
    if !width_f.is_finite() || !height_f.is_finite() || width_f <= 0.0 || height_f <= 0.0 {
        return Err(IoError::PngRender {
            message: "computed PNG dimensions are not finite".to_string(),
        });
    }

    let width = width_f as u64;
    let height = height_f as u64;
    let pixels = width.saturating_mul(height);

    if width > u64::from(options.max_dimension)
        || height > u64::from(options.max_dimension)
        || pixels > options.max_pixels
    {
        return Err(IoError::ImageTooLarge {
            width,
            height,
            pixels,
            max_dimension: options.max_dimension,
            max_pixels: options.max_pixels,
        });
    }

    let width_u32 = u32::try_from(width).map_err(|_| IoError::ImageTooLarge {
        width,
        height,
        pixels,
        max_dimension: options.max_dimension,
        max_pixels: options.max_pixels,
    })?;
    let height_u32 = u32::try_from(height).map_err(|_| IoError::ImageTooLarge {
        width,
        height,
        pixels,
        max_dimension: options.max_dimension,
        max_pixels: options.max_pixels,
    })?;

    let mut pixmap =
        resvg::tiny_skia::Pixmap::new(width_u32, height_u32).ok_or_else(|| IoError::PngRender {
            message: format!("failed to allocate {width_u32}x{height_u32} pixel buffer"),
        })?;

    let scale_f32 = factor as f32;
    let transform = resvg::tiny_skia::Transform::from_scale(scale_f32, scale_f32);
    resvg::render(&tree, transform, &mut pixmap.as_mut());

    pixmap.encode_png().map_err(|err| IoError::PngRender {
        message: format!("PNG encoding error: {err}"),
    })
}
