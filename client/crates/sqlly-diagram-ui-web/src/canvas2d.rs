//! Renderer-neutral Canvas2D command emitter and `wasm32` executor (Spec §9).
//!
//! [`emit_canvas2d_ops`] lowers a [`sqlly_diagram_scene::DrawList`] into a
//! deterministic sequence of [`Canvas2dOp`] instructions with balanced
//! [`Canvas2dOp::Save`] / [`Canvas2dOp::Restore`] pairs, valid CSS `rgba(...)`
//! color strings, and strict Spec §9 z-order (`background < areas < edges <
//! cards < ports < notes < overlays < cursors`).
//!
//! On `wasm32`, [`execute_draw_list_on_canvas2d`] executes a [`DrawList`]
//! directly onto a [`web_sys::CanvasRenderingContext2d`] with state
//! deduplication, batched grid paths, and zero intermediate op-buffer
//! allocation, while [`execute_canvas2d_ops`] replays a [`Canvas2dOp`] slice.

use std::fmt::Write as _;

use sqlly_diagram_model::{EntityKind, Rgba8};
#[cfg(target_arch = "wasm32")]
use sqlly_diagram_scene::HandleId;
use sqlly_diagram_scene::Rect;
use sqlly_diagram_scene::primitive::{
    AREA_RADIUS, ARROW_SIZE, CARD_RADIUS, CURSOR_ICON_SIZE, HANDLE_RADIUS, HEADER_ICON_SIZE,
    NOTE_RADIUS, PORT_HALF_SIZE,
};
use sqlly_diagram_scene::{
    Badge, DrawList, EdgeKind, IconKind, OverlayDraw, Primitive, PrimitiveList, Stroke, TextAlign,
    TextWeight,
};

/// Default dash pattern in logical pixels for dashed strokes (dependency and
/// logical edges, marquees, snap guides, drag ghosts).
pub const DEFAULT_DASH_PATTERN: [f64; 2] = [6.0, 4.0];

/// Default foreground color for text runs when no accent overrides it.
const TEXT_COLOR: Rgba8 = Rgba8::new(24, 24, 27, 255);
/// Default muted color for secondary text (types, schema badges).
const MUTED_TEXT_COLOR: Rgba8 = Rgba8::new(113, 113, 122, 255);
/// Default accent color for selection outlines, active handles and highlights.
const ACCENT_COLOR: Rgba8 = Rgba8::new(59, 130, 246, 255);
/// Translucent marquee fill tint.
const MARQUEE_FILL: Rgba8 = Rgba8::new(59, 130, 246, 32);
/// Subtle hover outline color.
const HOVER_COLOR: Rgba8 = Rgba8::new(147, 197, 253, 255);
/// Handle fill color.
const HANDLE_FILL: Rgba8 = Rgba8::new(255, 255, 255, 255);
/// Highlighted row background tint.
const ROW_HIGHLIGHT_FILL: Rgba8 = Rgba8::new(59, 130, 246, 24);
/// Maximum grid lines per axis emitted from a single background grid.
const MAX_GRID_LINES_PER_AXIS: usize = 2048;
/// Minimum effective font size (logical px) drawn directly onto Canvas2D.
#[cfg(target_arch = "wasm32")]
const MIN_CANVAS2D_FONT_SIZE: f64 = 4.0;

/// Alpha for area background fills (~10%, matching GPUI's `AREA_FILL_ALPHA`).
#[cfg(target_arch = "wasm32")]
const AREA_FILL_ALPHA: u8 = 26;
/// Alpha for area borders (~50%, matching GPUI's `AREA_BORDER_ALPHA`).
#[cfg(target_arch = "wasm32")]
const AREA_BORDER_ALPHA: u8 = 128;
/// Alpha for note background tints (~25%, matching GPUI's `NOTE_FILL_ALPHA`).
#[cfg(target_arch = "wasm32")]
const NOTE_FILL_ALPHA: u8 = 64;

/// Theme palette for Canvas2D rendering, matching SQLly's `DESIGN.md` tokens.
///
/// Chrome surfaces, hairlines, ink, and accents come from this palette while
/// per-entity, per-area, and per-note data colors from the [`DrawList`] are
/// preserved and blended appropriately in both Light and Dark themes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CanvasTheme {
    /// Canvas background fill (`#ffffff` light / `#1e1e1e` dark).
    pub canvas_bg: Rgba8,
    /// Subtle grid line stroke color.
    pub grid: Rgba8,
    /// Card body background fill (`#ffffff` light / `#2c2c2d` dark).
    pub card_bg: Rgba8,
    /// Default hairline border for cards, row dividers, and notes.
    pub border: Rgba8,
    /// Primary text ink (`#1e1e1e` light / `#d4d4d4` dark).
    pub ink: Rgba8,
    /// Secondary muted text ink (`#6b6b70` light / `#8a8a8e` dark).
    pub muted_ink: Rgba8,
    /// Default unselected edge stroke color.
    pub edge: Rgba8,
    /// Accent color for selection, active handles, ports, and snap guides
    /// (`#d97706` light / `#f59e0b` dark).
    pub accent: Rgba8,
    /// Hover outline color.
    pub hover: Rgba8,
    /// Translucent marquee selection fill.
    pub marquee_fill: Rgba8,
    /// Translucent highlighted column row fill.
    pub row_highlight: Rgba8,
    /// Handle / port interior fill (`#ffffff` light / `#1e1e1e` dark).
    pub handle_fill: Rgba8,
    /// Default neutral card header fill when an entity has no custom color.
    pub default_header: Rgba8,
    /// Minimap background fill.
    pub minimap_bg: Rgba8,
    /// Minimap viewport rectangle fill.
    pub minimap_viewport_fill: Rgba8,
}

impl CanvasTheme {
    /// SQLly Light palette (from `DESIGN.md`).
    #[must_use]
    pub const fn light() -> Self {
        Self {
            canvas_bg: Rgba8::new(255, 255, 255, 255),
            grid: Rgba8::new(235, 235, 237, 255),
            card_bg: Rgba8::new(255, 255, 255, 255),
            border: Rgba8::new(229, 229, 229, 255),
            ink: Rgba8::new(30, 30, 30, 255),
            muted_ink: Rgba8::new(107, 107, 112, 255),
            edge: Rgba8::new(138, 138, 146, 255),
            accent: Rgba8::new(217, 119, 6, 255),
            hover: Rgba8::new(217, 119, 6, 120),
            marquee_fill: Rgba8::new(217, 119, 6, 26),
            row_highlight: Rgba8::new(217, 119, 6, 28),
            handle_fill: Rgba8::new(255, 255, 255, 255),
            default_header: Rgba8::new(244, 244, 245, 255),
            minimap_bg: Rgba8::new(255, 255, 255, 235),
            minimap_viewport_fill: Rgba8::new(217, 119, 6, 36),
        }
    }

    /// SQLly Dark palette (from `DESIGN.md`).
    #[must_use]
    pub const fn dark() -> Self {
        Self {
            canvas_bg: Rgba8::new(30, 30, 30, 255),
            grid: Rgba8::new(45, 45, 48, 255),
            card_bg: Rgba8::new(44, 44, 45, 255),
            border: Rgba8::new(58, 58, 60, 255),
            ink: Rgba8::new(212, 212, 212, 255),
            muted_ink: Rgba8::new(138, 138, 142, 255),
            edge: Rgba8::new(130, 130, 138, 255),
            accent: Rgba8::new(245, 158, 11, 255),
            hover: Rgba8::new(245, 158, 11, 135),
            marquee_fill: Rgba8::new(245, 158, 11, 30),
            row_highlight: Rgba8::new(245, 158, 11, 34),
            handle_fill: Rgba8::new(30, 30, 30, 255),
            default_header: Rgba8::new(56, 56, 60, 255),
            minimap_bg: Rgba8::new(30, 30, 30, 235),
            minimap_viewport_fill: Rgba8::new(245, 158, 11, 40),
        }
    }
}

/// High-contrast ink color (light or dark) for text drawn over an accent fill,
/// matching GPUI's luminance threshold so card titles stay readable on every
/// entity color in Light and Dark modes.
#[must_use]
pub fn header_ink_for(accent: Rgba8) -> Rgba8 {
    let luma =
        (0.299 * f64::from(accent.r) + 0.587 * f64::from(accent.g) + 0.114 * f64::from(accent.b))
            / 255.0;
    if luma > 0.62 {
        Rgba8::new(17, 24, 39, 255)
    } else {
        Rgba8::new(248, 250, 252, 255)
    }
}

#[cfg(target_arch = "wasm32")]
const fn with_alpha(color: Rgba8, alpha: u8) -> Rgba8 {
    Rgba8::new(color.r, color.g, color.b, alpha)
}

/// One projected entity card rectangle inside a [`MinimapOverlay`].
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct MinimapCard {
    /// Card rectangle in viewport logical pixels.
    pub rect: Rect,
    /// Accent color for the card dot/rectangle.
    pub color: Rgba8,
    /// True when the card is currently selected.
    pub selected: bool,
}

/// Pre-projected minimap overlay drawn in the bottom-right corner of the canvas.
#[derive(Clone, PartialEq, Debug)]
pub struct MinimapOverlay {
    /// Outer minimap frame in viewport logical pixels.
    pub frame: Rect,
    /// Projected entity cards inside the minimap.
    pub cards: Vec<MinimapCard>,
    /// Current camera viewport rectangle projected into the minimap.
    pub viewport: Rect,
}

/// Stroke parameters for a Canvas2D path or rectangle.
#[derive(Clone, PartialEq, Debug)]
pub struct Canvas2dStroke {
    /// CSS `rgba(r, g, b, a)` stroke color.
    pub color: String,
    /// Line width in logical pixels.
    pub width: f64,
    /// Line dash pattern (`empty` for solid strokes).
    pub dash: Vec<f64>,
}

/// Horizontal text alignment mapped to Canvas2D `textAlign`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CanvasTextAlign {
    /// Left-aligned (`"left"`).
    Left,
    /// Center-aligned (`"center"`).
    Center,
    /// Right-aligned (`"right"`).
    Right,
}

impl CanvasTextAlign {
    /// CSS / Canvas2D `textAlign` keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            CanvasTextAlign::Left => "left",
            CanvasTextAlign::Center => "center",
            CanvasTextAlign::Right => "right",
        }
    }
}

/// Vertical text baseline mapped to Canvas2D `textBaseline`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CanvasTextBaseline {
    /// Top of the em square (`"top"`).
    Top,
    /// Middle of the em square (`"middle"`).
    Middle,
}

impl CanvasTextBaseline {
    /// CSS / Canvas2D `textBaseline` keyword.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            CanvasTextBaseline::Top => "top",
            CanvasTextBaseline::Middle => "middle",
        }
    }
}

/// One deterministic Canvas2D drawing instruction in viewport logical pixels.
#[derive(Clone, PartialEq, Debug)]
pub enum Canvas2dOp {
    /// Push the Canvas2D state stack (`ctx.save()`).
    Save,
    /// Pop the Canvas2D state stack (`ctx.restore()`).
    Restore,
    /// Clear a rectangular viewport region (`ctx.clearRect`).
    ClearRect {
        /// Left edge.
        x: f64,
        /// Top edge.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
    },
    /// Fill an axis-aligned rectangle (`ctx.fillRect`).
    FillRect {
        /// Left edge.
        x: f64,
        /// Top edge.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
        /// CSS `rgba(...)` fill color.
        color: String,
    },
    /// Stroke an axis-aligned rectangle (`ctx.strokeRect`).
    StrokeRect {
        /// Left edge.
        x: f64,
        /// Top edge.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
        /// Stroke style.
        stroke: Canvas2dStroke,
    },
    /// Fill and/or stroke a rounded rectangle path.
    RoundedRect {
        /// Left edge.
        x: f64,
        /// Top edge.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
        /// Corner radius in logical pixels.
        radius: f64,
        /// Optional CSS `rgba(...)` fill color.
        fill: Option<String>,
        /// Optional border stroke.
        stroke: Option<Canvas2dStroke>,
    },
    /// Apply a rounded-rectangle clip path (`ctx.clip()`). Always paired with
    /// an enclosing [`Canvas2dOp::Save`] and matching [`Canvas2dOp::Restore`].
    ClipRoundedRect {
        /// Left edge.
        x: f64,
        /// Top edge.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
        /// Corner radius in logical pixels (`0.0` for sharp corners).
        radius: f64,
    },
    /// Stroke an open polyline through `points`.
    Polyline {
        /// Ordered vertices in viewport logical pixels.
        points: Vec<(f64, f64)>,
        /// Stroke style.
        stroke: Canvas2dStroke,
    },
    /// Fill a directional triangular arrowhead pointing from `from` into `tip`.
    Arrow {
        /// Arrowhead tip in viewport logical pixels.
        tip: (f64, f64),
        /// Preceding point establishing the incoming direction.
        from: (f64, f64),
        /// Arrowhead length in logical pixels.
        size: f64,
        /// CSS `rgba(...)` fill color.
        color: String,
    },
    /// Draw a single line of text (`ctx.fillText`).
    Text {
        /// Anchor X in logical pixels.
        x: f64,
        /// Anchor Y in logical pixels.
        y: f64,
        /// UTF-8 text content.
        content: String,
        /// Maximum width in logical pixels.
        max_width: f64,
        /// CSS font specification string.
        font: String,
        /// CSS `rgba(...)` text color.
        color: String,
        /// Horizontal alignment relative to `x`.
        align: CanvasTextAlign,
        /// Vertical baseline relative to `y`.
        baseline: CanvasTextBaseline,
    },
    /// Draw a vector icon glyph fitted into `(x, y, w, h)`.
    Icon {
        /// Left edge.
        x: f64,
        /// Top edge.
        y: f64,
        /// Width.
        w: f64,
        /// Height.
        h: f64,
        /// Symbolic icon kind.
        icon: IconKind,
        /// CSS `rgba(...)` foreground color.
        color: String,
    },
}

/// Packs an [`Rgba8`] into a single `u32` key (`0xRRGGBBAA`).
#[inline]
const fn pack_rgba(color: Rgba8) -> u32 {
    ((color.r as u32) << 24) | ((color.g as u32) << 16) | ((color.b as u32) << 8) | (color.a as u32)
}

/// Formats an [`Rgba8`] color into a deterministic, valid CSS `rgba(r, g, b, a)`
/// string in a single allocation.
#[must_use]
pub fn format_rgba(color: Rgba8) -> String {
    let mut out = String::with_capacity(28);
    let _ = write!(out, "rgba({}, {}, {}, ", color.r, color.g, color.b);
    match color.a {
        0 => out.push('0'),
        255 => out.push('1'),
        a => {
            let start = out.len();
            let _ = write!(out, "{:.4}", f64::from(a) / 255.0);
            let trimmed_len = out[start..]
                .trim_end_matches('0')
                .trim_end_matches('.')
                .len();
            out.truncate(start + trimmed_len);
        }
    }
    out.push(')');
    out
}

/// Formats a CSS font string for a text run.
#[must_use]
pub fn format_font(font_size: f64, weight: TextWeight) -> String {
    let css_weight = match weight {
        TextWeight::Regular => "400",
        TextWeight::Bold => "600",
    };
    let size = if font_size.is_finite() && font_size > 0.0 {
        font_size
    } else {
        12.0
    };
    format!("{css_weight} {size}px system-ui, -apple-system, sans-serif")
}

/// Per-frame style string cache: diagrams typically use <20 distinct colors
/// and <6 distinct `(font_size, weight)` combinations per frame, so a small
/// linear-scanned cache avoids thousands of float-formatting allocations.
struct StyleCache {
    colors: Vec<(u32, String)>,
    fonts: Vec<((u64, TextWeight), String)>,
}

impl StyleCache {
    fn new() -> Self {
        Self {
            colors: Vec::with_capacity(16),
            fonts: Vec::with_capacity(8),
        }
    }

    #[inline]
    fn color_str(&mut self, color: Rgba8) -> &str {
        let key = pack_rgba(color);
        if let Some(idx) = self.colors.iter().position(|(k, _)| *k == key) {
            return &self.colors[idx].1;
        }
        let formatted = format_rgba(color);
        self.colors.push((key, formatted));
        &self.colors.last().expect("just pushed").1
    }

    #[inline]
    fn color_owned(&mut self, color: Rgba8) -> String {
        self.color_str(color).to_owned()
    }

    #[inline]
    fn font_str(&mut self, font_size: f64, weight: TextWeight) -> &str {
        let norm = if font_size.is_finite() && font_size > 0.0 {
            font_size
        } else {
            12.0
        };
        let key = (norm.to_bits(), weight);
        if let Some(idx) = self.fonts.iter().position(|(k, _)| *k == key) {
            return &self.fonts[idx].1;
        }
        let formatted = format_font(norm, weight);
        self.fonts.push((key, formatted));
        &self.fonts.last().expect("just pushed").1
    }

    #[inline]
    fn font_owned(&mut self, font_size: f64, weight: TextWeight) -> String {
        self.font_str(font_size, weight).to_owned()
    }

    #[inline]
    fn stroke(&mut self, stroke: Stroke) -> Canvas2dStroke {
        Canvas2dStroke {
            color: self.color_owned(stroke.color),
            width: stroke.width,
            dash: if stroke.dashed {
                DEFAULT_DASH_PATTERN.to_vec()
            } else {
                Vec::new()
            },
        }
    }
}

#[inline]
fn convert_align(align: TextAlign) -> CanvasTextAlign {
    match align {
        TextAlign::Left => CanvasTextAlign::Left,
        TextAlign::Center => CanvasTextAlign::Center,
        TextAlign::Right => CanvasTextAlign::Right,
    }
}

#[inline]
fn entity_kind_icon(kind: EntityKind) -> IconKind {
    match kind {
        EntityKind::Table => IconKind::Table,
        EntityKind::View => IconKind::View,
        EntityKind::MaterializedView => IconKind::MaterializedView,
        EntityKind::ExternalPlaceholder => IconKind::ExternalPlaceholder,
    }
}

#[inline]
fn badge_icon(badge: Badge) -> IconKind {
    match badge {
        Badge::PrimaryKey => IconKind::BadgePrimaryKey,
        Badge::ForeignKey => IconKind::BadgeForeignKey,
        Badge::Unique => IconKind::BadgeUnique,
        Badge::Nullable => IconKind::BadgeNullable,
    }
}

fn estimate_op_capacity(list: &DrawList) -> usize {
    let grid_est = match &list.background.grid {
        Some(g) if g.spacing.is_finite() && g.spacing > 0.0 => {
            let (vw, vh) = list.viewport;
            if vw.is_finite() && vh.is_finite() && vw > 0.0 && vh > 0.0 {
                ((vw / g.spacing).ceil() as usize + (vh / g.spacing).ceil() as usize + 2)
                    .min(MAX_GRID_LINES_PER_AXIS * 2)
            } else {
                0
            }
        }
        _ => 0,
    };
    let row_count: usize = list.cards.iter().map(|c| c.rows.len()).sum();
    4 + grid_est
        + list.areas.len() * 6
        + list.edges.len() * 4
        + list.cards.len() * 9
        + row_count * 4
        + list.ports.len()
        + list.notes.len() * 5
        + list.overlays.len() * 2
        + list.cursors.len() * 3
}

/// Translates a [`DrawList`] directly into a deterministic sequence of
/// [`Canvas2dOp`] commands in Spec §9 z-order without building an intermediate
/// [`PrimitiveList`].
#[must_use]
pub fn emit_canvas2d_ops(list: &DrawList) -> Vec<Canvas2dOp> {
    let (vw, vh) = list.viewport;
    let mut ops = Vec::with_capacity(estimate_op_capacity(list));
    let mut styles = StyleCache::new();

    ops.push(Canvas2dOp::Save);
    if vw.is_finite() && vh.is_finite() && vw > 0.0 && vh > 0.0 {
        ops.push(Canvas2dOp::ClearRect {
            x: 0.0,
            y: 0.0,
            w: vw,
            h: vh,
        });
    }

    // 1. Background + Grid.
    ops.push(Canvas2dOp::FillRect {
        x: 0.0,
        y: 0.0,
        w: vw,
        h: vh,
        color: styles.color_owned(list.background.fill),
    });
    if let Some(grid) = &list.background.grid
        && grid.spacing.is_finite()
        && grid.spacing > 0.0
        && vw.is_finite()
        && vh.is_finite()
        && vw > 0.0
        && vh > 0.0
    {
        let grid_color = styles.color_owned(grid.color);
        let mut x = grid.offset.0.rem_euclid(grid.spacing);
        let mut count = 0;
        while x <= vw && count < MAX_GRID_LINES_PER_AXIS {
            ops.push(Canvas2dOp::Polyline {
                points: vec![(x, 0.0), (x, vh)],
                stroke: Canvas2dStroke {
                    color: grid_color.clone(),
                    width: 1.0,
                    dash: Vec::new(),
                },
            });
            x += grid.spacing;
            count += 1;
        }
        let mut y = grid.offset.1.rem_euclid(grid.spacing);
        let mut count = 0;
        while y <= vh && count < MAX_GRID_LINES_PER_AXIS {
            ops.push(Canvas2dOp::Polyline {
                points: vec![(0.0, y), (vw, y)],
                stroke: Canvas2dStroke {
                    color: grid_color.clone(),
                    width: 1.0,
                    dash: Vec::new(),
                },
            });
            y += grid.spacing;
            count += 1;
        }
    }

    // 2. Areas.
    for area in &list.areas {
        let fill = styles.color_owned(area.fill);
        let border = styles.color_owned(area.border);
        ops.push(Canvas2dOp::RoundedRect {
            x: area.rect.x,
            y: area.rect.y,
            w: area.rect.w,
            h: area.rect.h,
            radius: AREA_RADIUS,
            fill: Some(fill),
            stroke: Some(Canvas2dStroke {
                color: border.clone(),
                width: if area.selected { 2.0 } else { 1.0 },
                dash: if area.dragging {
                    DEFAULT_DASH_PATTERN.to_vec()
                } else {
                    Vec::new()
                },
            }),
        });
        ops.push(Canvas2dOp::Save);
        ops.push(Canvas2dOp::ClipRoundedRect {
            x: area.rect.x,
            y: area.rect.y,
            w: area.rect.w,
            h: area.rect.h,
            radius: AREA_RADIUS,
        });
        let weight = if area.collapsed {
            TextWeight::Bold
        } else {
            TextWeight::Regular
        };
        ops.push(Canvas2dOp::Text {
            x: area.rect.x + 8.0,
            y: area.rect.y + 6.0,
            content: area.label.content.clone(),
            max_width: area.label.max_width,
            font: styles.font_owned(area.label.font_size, weight),
            color: border.clone(),
            align: CanvasTextAlign::Left,
            baseline: CanvasTextBaseline::Middle,
        });
        if area.collapsed {
            ops.push(Canvas2dOp::Icon {
                x: area.rect.x + area.rect.w - HEADER_ICON_SIZE - 6.0,
                y: area.rect.y + 6.0,
                w: HEADER_ICON_SIZE,
                h: HEADER_ICON_SIZE,
                icon: IconKind::Collapsed,
                color: border,
            });
        }
        ops.push(Canvas2dOp::Restore);
    }

    // 3. Edges.
    for edge in &list.edges {
        let color = styles.color_owned(edge.color);
        let dashed = edge.kind != EdgeKind::ForeignKey;
        if edge.polyline.len() >= 2 {
            ops.push(Canvas2dOp::Polyline {
                points: edge.polyline.clone(),
                stroke: Canvas2dStroke {
                    color: color.clone(),
                    width: edge.width,
                    dash: if dashed {
                        DEFAULT_DASH_PATTERN.to_vec()
                    } else {
                        Vec::new()
                    },
                },
            });
        }
        if edge.arrow_end && edge.polyline.len() >= 2 {
            let n = edge.polyline.len();
            ops.push(Canvas2dOp::Arrow {
                tip: edge.polyline[n - 1],
                from: edge.polyline[n - 2],
                size: ARROW_SIZE,
                color: color.clone(),
            });
        }
        if let (Some(run), Some(&start)) = (&edge.start_cardinality, edge.polyline.first()) {
            ops.push(Canvas2dOp::Text {
                x: start.0 + 4.0,
                y: start.1 - 4.0,
                content: run.content.clone(),
                max_width: run.max_width,
                font: styles.font_owned(run.font_size, TextWeight::Regular),
                color: color.clone(),
                align: CanvasTextAlign::Left,
                baseline: CanvasTextBaseline::Middle,
            });
        }
        if let (Some(run), Some(&end)) = (&edge.end_cardinality, edge.polyline.last()) {
            ops.push(Canvas2dOp::Text {
                x: end.0 - 4.0,
                y: end.1 - 4.0,
                content: run.content.clone(),
                max_width: run.max_width,
                font: styles.font_owned(run.font_size, TextWeight::Regular),
                color,
                align: CanvasTextAlign::Right,
                baseline: CanvasTextBaseline::Middle,
            });
        }
    }

    // 4. Cards.
    for card in &list.cards {
        let fill = styles.color_owned(card.fill);
        let border = styles.color_owned(card.border);
        let accent = styles.color_owned(card.accent);
        let text_color = styles.color_owned(TEXT_COLOR);
        let muted_color = styles.color_owned(MUTED_TEXT_COLOR);

        ops.push(Canvas2dOp::RoundedRect {
            x: card.frame.x,
            y: card.frame.y,
            w: card.frame.w,
            h: card.frame.h,
            radius: CARD_RADIUS,
            fill: Some(fill),
            stroke: Some(Canvas2dStroke {
                color: border,
                width: 1.0,
                dash: if card.dragging {
                    DEFAULT_DASH_PATTERN.to_vec()
                } else {
                    Vec::new()
                },
            }),
        });
        ops.push(Canvas2dOp::Save);
        ops.push(Canvas2dOp::ClipRoundedRect {
            x: card.frame.x,
            y: card.frame.y,
            w: card.frame.w,
            h: card.frame.h,
            radius: CARD_RADIUS,
        });
        ops.push(Canvas2dOp::FillRect {
            x: card.header.x,
            y: card.header.y,
            w: card.header.w,
            h: card.header.h,
            color: accent,
        });
        let icon_y = card.header.y + (card.header.h - HEADER_ICON_SIZE).max(0.0) * 0.5;
        ops.push(Canvas2dOp::Icon {
            x: card.header.x + 6.0,
            y: icon_y,
            w: HEADER_ICON_SIZE,
            h: HEADER_ICON_SIZE,
            icon: entity_kind_icon(card.kind),
            color: text_color.clone(),
        });
        let title_x = card.header.x + 6.0 + HEADER_ICON_SIZE + 4.0;
        let title_y = card.header.y + card.header.h * 0.5;
        ops.push(Canvas2dOp::Text {
            x: title_x,
            y: title_y,
            content: card.title.content.clone(),
            max_width: card.title.max_width,
            font: styles.font_owned(card.title.font_size, TextWeight::Bold),
            color: text_color.clone(),
            align: CanvasTextAlign::Left,
            baseline: CanvasTextBaseline::Middle,
        });
        if let Some(schema) = &card.schema {
            ops.push(Canvas2dOp::Text {
                x: card.header.x + card.header.w - 6.0,
                y: title_y,
                content: schema.content.clone(),
                max_width: schema.max_width,
                font: styles.font_owned(schema.font_size, TextWeight::Regular),
                color: muted_color.clone(),
                align: CanvasTextAlign::Right,
                baseline: CanvasTextBaseline::Middle,
            });
        }
        let mut right_cursor = card.header.x + card.header.w - 6.0;
        if card.locked {
            right_cursor -= HEADER_ICON_SIZE;
            ops.push(Canvas2dOp::Icon {
                x: right_cursor,
                y: icon_y,
                w: HEADER_ICON_SIZE,
                h: HEADER_ICON_SIZE,
                icon: IconKind::Lock,
                color: muted_color.clone(),
            });
            right_cursor -= 4.0;
        }
        if card.has_comment {
            right_cursor -= HEADER_ICON_SIZE;
            ops.push(Canvas2dOp::Icon {
                x: right_cursor,
                y: icon_y,
                w: HEADER_ICON_SIZE,
                h: HEADER_ICON_SIZE,
                icon: IconKind::Comment,
                color: muted_color.clone(),
            });
        }

        for row in &card.rows {
            if row.highlighted {
                ops.push(Canvas2dOp::FillRect {
                    x: row.rect.x,
                    y: row.rect.y,
                    w: row.rect.w,
                    h: row.rect.h,
                    color: styles.color_owned(ROW_HIGHLIGHT_FILL),
                });
            }
            let row_mid_y = row.rect.y + row.rect.h * 0.5;
            let row_text_color = if row.highlighted {
                styles.color_owned(ACCENT_COLOR)
            } else {
                text_color.clone()
            };
            let row_type_color = if row.highlighted {
                row_text_color.clone()
            } else {
                muted_color.clone()
            };
            let name_weight = if row.highlighted {
                TextWeight::Bold
            } else {
                TextWeight::Regular
            };
            ops.push(Canvas2dOp::Text {
                x: row.rect.x + 6.0,
                y: row_mid_y,
                content: row.name.content.clone(),
                max_width: row.name.max_width,
                font: styles.font_owned(row.name.font_size, name_weight),
                color: row_text_color.clone(),
                align: CanvasTextAlign::Left,
                baseline: CanvasTextBaseline::Middle,
            });
            for &(badge, badge_rect) in &row.badges {
                ops.push(Canvas2dOp::Icon {
                    x: badge_rect.x,
                    y: badge_rect.y,
                    w: badge_rect.w,
                    h: badge_rect.h,
                    icon: badge_icon(badge),
                    color: row_text_color.clone(),
                });
            }
            ops.push(Canvas2dOp::Text {
                x: row.rect.x + row.rect.w - 6.0,
                y: row_mid_y,
                content: row.type_text.content.clone(),
                max_width: row.type_text.max_width,
                font: styles.font_owned(row.type_text.font_size, TextWeight::Regular),
                color: row_type_color,
                align: CanvasTextAlign::Right,
                baseline: CanvasTextBaseline::Middle,
            });
            if row.has_comment {
                let sz = (row.rect.h - 6.0).clamp(6.0, HEADER_ICON_SIZE);
                ops.push(Canvas2dOp::Icon {
                    x: row.rect.x + row.rect.w - sz - 4.0,
                    y: row.rect.y + (row.rect.h - sz) * 0.5,
                    w: sz,
                    h: sz,
                    icon: IconKind::Comment,
                    color: muted_color.clone(),
                });
            }
        }
        ops.push(Canvas2dOp::Restore);
    }

    // 5. Ports.
    if !list.ports.is_empty() {
        let accent = styles.color_owned(ACCENT_COLOR);
        let handle_fill = styles.color_owned(HANDLE_FILL);
        let r = PORT_HALF_SIZE;
        let d = 2.0 * r;
        for port in &list.ports {
            let fill = if port.highlighted || port.hovered {
                accent.clone()
            } else {
                handle_fill.clone()
            };
            ops.push(Canvas2dOp::RoundedRect {
                x: port.position.0 - r,
                y: port.position.1 - r,
                w: d,
                h: d,
                radius: r,
                fill: Some(fill),
                stroke: Some(Canvas2dStroke {
                    color: accent.clone(),
                    width: 1.0,
                    dash: Vec::new(),
                }),
            });
        }
    }

    // 6. Notes.
    for note in &list.notes {
        let fill = styles.color_owned(note.fill);
        let border = styles.color_owned(note.border);
        let text_color = styles.color_owned(TEXT_COLOR);
        ops.push(Canvas2dOp::RoundedRect {
            x: note.rect.x,
            y: note.rect.y,
            w: note.rect.w,
            h: note.rect.h,
            radius: NOTE_RADIUS,
            fill: Some(fill),
            stroke: Some(Canvas2dStroke {
                color: border,
                width: if note.selected { 2.0 } else { 1.0 },
                dash: if note.dragging {
                    DEFAULT_DASH_PATTERN.to_vec()
                } else {
                    Vec::new()
                },
            }),
        });
        ops.push(Canvas2dOp::Save);
        ops.push(Canvas2dOp::ClipRoundedRect {
            x: note.rect.x,
            y: note.rect.y,
            w: note.rect.w,
            h: note.rect.h,
            radius: NOTE_RADIUS,
        });
        ops.push(Canvas2dOp::Text {
            x: note.rect.x + 6.0,
            y: note.rect.y + 6.0,
            content: note.text.content.clone(),
            max_width: note.text.max_width,
            font: styles.font_owned(note.text.font_size, TextWeight::Regular),
            color: text_color,
            align: CanvasTextAlign::Left,
            baseline: CanvasTextBaseline::Middle,
        });
        ops.push(Canvas2dOp::Restore);
    }

    // 7. Overlays.
    for overlay in &list.overlays {
        match overlay {
            OverlayDraw::SelectionOutline { rect } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: CARD_RADIUS,
                    fill: None,
                    stroke: Some(Canvas2dStroke {
                        color: styles.color_owned(ACCENT_COLOR),
                        width: 2.0,
                        dash: Vec::new(),
                    }),
                });
            }
            OverlayDraw::HoverOutline { rect } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: CARD_RADIUS,
                    fill: None,
                    stroke: Some(Canvas2dStroke {
                        color: styles.color_owned(HOVER_COLOR),
                        width: 1.5,
                        dash: Vec::new(),
                    }),
                });
            }
            OverlayDraw::Marquee { rect } => {
                ops.push(Canvas2dOp::FillRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    color: styles.color_owned(MARQUEE_FILL),
                });
                ops.push(Canvas2dOp::StrokeRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    stroke: Canvas2dStroke {
                        color: styles.color_owned(ACCENT_COLOR),
                        width: 1.0,
                        dash: DEFAULT_DASH_PATTERN.to_vec(),
                    },
                });
            }
            OverlayDraw::ConnectPreview { polyline, color } => {
                let c = styles.color_owned(*color);
                if polyline.len() >= 2 {
                    ops.push(Canvas2dOp::Polyline {
                        points: polyline.clone(),
                        stroke: Canvas2dStroke {
                            color: c.clone(),
                            width: 1.5,
                            dash: DEFAULT_DASH_PATTERN.to_vec(),
                        },
                    });
                    let n = polyline.len();
                    ops.push(Canvas2dOp::Arrow {
                        tip: polyline[n - 1],
                        from: polyline[n - 2],
                        size: ARROW_SIZE,
                        color: c,
                    });
                }
            }
            OverlayDraw::ConnectTarget { rect } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: CARD_RADIUS,
                    fill: None,
                    stroke: Some(Canvas2dStroke {
                        color: styles.color_owned(ACCENT_COLOR),
                        width: 2.0,
                        dash: Vec::new(),
                    }),
                });
            }
            OverlayDraw::DragOutline { rect } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: CARD_RADIUS,
                    fill: None,
                    stroke: Some(Canvas2dStroke {
                        color: styles.color_owned(ACCENT_COLOR),
                        width: 1.5,
                        dash: DEFAULT_DASH_PATTERN.to_vec(),
                    }),
                });
            }
            OverlayDraw::Handle { rect, .. } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: HANDLE_RADIUS,
                    fill: Some(styles.color_owned(HANDLE_FILL)),
                    stroke: Some(Canvas2dStroke {
                        color: styles.color_owned(ACCENT_COLOR),
                        width: 1.5,
                        dash: Vec::new(),
                    }),
                });
            }
            OverlayDraw::SnapGuide { from, to } => {
                ops.push(Canvas2dOp::Polyline {
                    points: vec![*from, *to],
                    stroke: Canvas2dStroke {
                        color: styles.color_owned(ACCENT_COLOR),
                        width: 1.0,
                        dash: DEFAULT_DASH_PATTERN.to_vec(),
                    },
                });
            }
            OverlayDraw::RemoteSelection { rect, color } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: CARD_RADIUS,
                    fill: None,
                    stroke: Some(Canvas2dStroke {
                        color: styles.color_owned(*color),
                        width: 2.0,
                        dash: Vec::new(),
                    }),
                });
            }
            OverlayDraw::RemoteDrag { rect, color, label } => {
                let c = styles.color_owned(*color);
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: CARD_RADIUS,
                    fill: None,
                    stroke: Some(Canvas2dStroke {
                        color: c.clone(),
                        width: 1.5,
                        dash: DEFAULT_DASH_PATTERN.to_vec(),
                    }),
                });
                ops.push(Canvas2dOp::Text {
                    x: rect.x + 4.0,
                    y: rect.y - 4.0,
                    content: label.content.clone(),
                    max_width: label.max_width,
                    font: styles.font_owned(label.font_size, TextWeight::Bold),
                    color: c,
                    align: CanvasTextAlign::Left,
                    baseline: CanvasTextBaseline::Middle,
                });
            }
        }
    }

    // 8. Cursors.
    for cursor in &list.cursors {
        let (x, y) = cursor.position;
        let c = styles.color_owned(cursor.color);
        ops.push(Canvas2dOp::Icon {
            x,
            y,
            w: CURSOR_ICON_SIZE,
            h: CURSOR_ICON_SIZE,
            icon: IconKind::Cursor,
            color: c.clone(),
        });
        let pill_w = cursor.label.max_width.min(120.0);
        let pill_h = (cursor.label.font_size + 6.0).max(16.0);
        ops.push(Canvas2dOp::RoundedRect {
            x: x + 12.0,
            y: y + 12.0,
            w: pill_w,
            h: pill_h,
            radius: 3.0,
            fill: Some(c),
            stroke: None,
        });
        ops.push(Canvas2dOp::Text {
            x: x + 16.0,
            y: y + 12.0 + pill_h * 0.5,
            content: cursor.label.content.clone(),
            max_width: cursor.label.max_width,
            font: styles.font_owned(cursor.label.font_size, TextWeight::Bold),
            color: styles.color_owned(HANDLE_FILL),
            align: CanvasTextAlign::Left,
            baseline: CanvasTextBaseline::Middle,
        });
    }

    ops.push(Canvas2dOp::Restore);
    ops
}

/// Translates a pre-built [`PrimitiveList`] into a deterministic sequence of
/// [`Canvas2dOp`] commands.
#[must_use]
pub fn emit_canvas2d_ops_from_primitives(primitives: &PrimitiveList) -> Vec<Canvas2dOp> {
    let (vw, vh) = primitives.viewport;
    let mut ops = Vec::with_capacity(primitives.items.len() + 3);
    let mut styles = StyleCache::new();

    ops.push(Canvas2dOp::Save);
    if vw.is_finite() && vh.is_finite() && vw > 0.0 && vh > 0.0 {
        ops.push(Canvas2dOp::ClearRect {
            x: 0.0,
            y: 0.0,
            w: vw,
            h: vh,
        });
    }

    for item in &primitives.items {
        match &item.primitive {
            Primitive::Rect { rect, fill, stroke } => {
                if let Some(fill) = fill {
                    ops.push(Canvas2dOp::FillRect {
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                        color: styles.color_owned(*fill),
                    });
                }
                if let Some(stroke) = stroke {
                    ops.push(Canvas2dOp::StrokeRect {
                        x: rect.x,
                        y: rect.y,
                        w: rect.w,
                        h: rect.h,
                        stroke: styles.stroke(*stroke),
                    });
                }
            }
            Primitive::RoundedRect {
                rect,
                radius,
                fill,
                stroke,
            } => {
                ops.push(Canvas2dOp::RoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: *radius,
                    fill: fill.map(|c| styles.color_owned(c)),
                    stroke: stroke.map(|s| styles.stroke(s)),
                });
            }
            Primitive::Polyline { points, stroke } => {
                if points.len() >= 2 {
                    ops.push(Canvas2dOp::Polyline {
                        points: points.clone(),
                        stroke: styles.stroke(*stroke),
                    });
                }
            }
            Primitive::Arrow {
                tip,
                from,
                color,
                size,
            } => {
                ops.push(Canvas2dOp::Arrow {
                    tip: *tip,
                    from: *from,
                    size: *size,
                    color: styles.color_owned(*color),
                });
            }
            Primitive::Text {
                origin,
                run,
                color,
                align,
                weight,
            } => {
                ops.push(Canvas2dOp::Text {
                    x: origin.0,
                    y: origin.1,
                    content: run.content.clone(),
                    max_width: run.max_width,
                    font: styles.font_owned(run.font_size, *weight),
                    color: styles.color_owned(*color),
                    align: convert_align(*align),
                    baseline: CanvasTextBaseline::Middle,
                });
            }
            Primitive::Icon { rect, icon, color } => {
                ops.push(Canvas2dOp::Icon {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    icon: *icon,
                    color: styles.color_owned(*color),
                });
            }
            Primitive::PushClip { rect, radius } => {
                ops.push(Canvas2dOp::Save);
                ops.push(Canvas2dOp::ClipRoundedRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                    radius: *radius,
                });
            }
            Primitive::PopClip => {
                ops.push(Canvas2dOp::Restore);
            }
        }
    }

    ops.push(Canvas2dOp::Restore);
    ops
}

/// Computes the two base vertices of a triangular arrowhead pointing from
/// `from` into `tip`. Returns `None` if `from` and `tip` coincide.
#[must_use]
pub fn arrow_wings(
    tip: (f64, f64),
    from: (f64, f64),
    size: f64,
) -> Option<((f64, f64), (f64, f64))> {
    let dx = tip.0 - from.0;
    let dy = tip.1 - from.1;
    let len = (dx * dx + dy * dy).sqrt();
    if !len.is_finite() || len <= f64::EPSILON || !size.is_finite() || size <= 0.0 {
        return None;
    }
    let ux = dx / len;
    let uy = dy / len;
    let half_w = size * 0.45;
    let base_x = tip.0 - ux * size;
    let base_y = tip.1 - uy * size;
    let left = (base_x - uy * half_w, base_y + ux * half_w);
    let right = (base_x + uy * half_w, base_y - ux * half_w);
    Some((left, right))
}

/// Deduplicated Canvas2D state tracker for direct `wasm32` execution.
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Copy, Default)]
struct TrackedState {
    fill: Option<u32>,
    stroke: Option<u32>,
    line_width: Option<u64>,
    dashed: Option<bool>,
    font: Option<(u64, TextWeight)>,
    align: Option<CanvasTextAlign>,
    baseline: Option<CanvasTextBaseline>,
}

#[cfg(target_arch = "wasm32")]
struct DirectCanvas2d<'a> {
    ctx: &'a web_sys::CanvasRenderingContext2d,
    styles: StyleCache,
    state: TrackedState,
    stack: Vec<TrackedState>,
    empty_dash: wasm_bindgen::JsValue,
    dashed_pattern: wasm_bindgen::JsValue,
    ops_count: usize,
}

#[cfg(target_arch = "wasm32")]
impl<'a> DirectCanvas2d<'a> {
    fn new(ctx: &'a web_sys::CanvasRenderingContext2d) -> Self {
        let empty = js_sys::Array::new();
        let dashed = js_sys::Array::new();
        for seg in DEFAULT_DASH_PATTERN {
            dashed.push(&wasm_bindgen::JsValue::from_f64(seg));
        }
        Self {
            ctx,
            styles: StyleCache::new(),
            state: TrackedState::default(),
            stack: Vec::with_capacity(4),
            empty_dash: empty.into(),
            dashed_pattern: dashed.into(),
            ops_count: 0,
        }
    }

    fn save(&mut self) {
        self.ctx.save();
        self.stack.push(self.state);
        self.ops_count += 1;
    }

    fn restore(&mut self) {
        self.ctx.restore();
        self.state = self.stack.pop().unwrap_or_default();
        self.ops_count += 1;
    }

    fn set_fill(&mut self, color: Rgba8) {
        let key = pack_rgba(color);
        if self.state.fill != Some(key) {
            let s = self.styles.color_str(color);
            self.ctx.set_fill_style_str(s);
            self.state.fill = Some(key);
        }
    }

    fn set_stroke(
        &mut self,
        color: Rgba8,
        width: f64,
        dashed: bool,
    ) -> Result<(), wasm_bindgen::JsValue> {
        let c_key = pack_rgba(color);
        if self.state.stroke != Some(c_key) {
            let s = self.styles.color_str(color);
            self.ctx.set_stroke_style_str(s);
            self.state.stroke = Some(c_key);
        }
        let w_key = width.to_bits();
        if self.state.line_width != Some(w_key) {
            self.ctx.set_line_width(width);
            self.state.line_width = Some(w_key);
        }
        if self.state.dashed != Some(dashed) {
            if dashed {
                self.ctx.set_line_dash(&self.dashed_pattern)?;
            } else {
                self.ctx.set_line_dash(&self.empty_dash)?;
            }
            self.state.dashed = Some(dashed);
        }
        Ok(())
    }

    fn fill_rect(&mut self, rect: Rect, color: Rgba8) {
        self.set_fill(color);
        self.ctx.fill_rect(rect.x, rect.y, rect.w, rect.h);
        self.ops_count += 1;
    }

    fn stroke_rect(
        &mut self,
        rect: Rect,
        color: Rgba8,
        width: f64,
        dashed: bool,
    ) -> Result<(), wasm_bindgen::JsValue> {
        self.set_stroke(color, width, dashed)?;
        self.ctx.stroke_rect(rect.x, rect.y, rect.w, rect.h);
        self.ops_count += 1;
        Ok(())
    }

    fn rounded_rect(
        &mut self,
        rect: Rect,
        radius: f64,
        fill: Option<Rgba8>,
        stroke: Option<(Rgba8, f64, bool)>,
    ) -> Result<(), wasm_bindgen::JsValue> {
        trace_rounded_rect(self.ctx, rect.x, rect.y, rect.w, rect.h, radius);
        if let Some(c) = fill {
            self.set_fill(c);
            self.ctx.fill();
        }
        if let Some((c, w, dashed)) = stroke {
            self.set_stroke(c, w, dashed)?;
            self.ctx.stroke();
        }
        self.ops_count += 1;
        Ok(())
    }

    fn push_clip(&mut self, rect: Rect, radius: f64) {
        self.save();
        trace_rounded_rect(self.ctx, rect.x, rect.y, rect.w, rect.h, radius);
        self.ctx.clip();
        self.ops_count += 1;
    }

    fn polyline(
        &mut self,
        points: &[(f64, f64)],
        color: Rgba8,
        width: f64,
        dashed: bool,
    ) -> Result<(), wasm_bindgen::JsValue> {
        if let Some((&first, rest)) = points.split_first() {
            if rest.is_empty() {
                return Ok(());
            }
            self.set_stroke(color, width, dashed)?;
            self.ctx.begin_path();
            self.ctx.move_to(first.0, first.1);
            for &(px, py) in rest {
                self.ctx.line_to(px, py);
            }
            self.ctx.stroke();
            self.ops_count += 1;
        }
        Ok(())
    }

    fn arrow(&mut self, tip: (f64, f64), from: (f64, f64), size: f64, color: Rgba8) {
        if let Some((left, right)) = arrow_wings(tip, from, size) {
            self.set_fill(color);
            self.ctx.begin_path();
            self.ctx.move_to(tip.0, tip.1);
            self.ctx.line_to(left.0, left.1);
            self.ctx.line_to(right.0, right.1);
            self.ctx.close_path();
            self.ctx.fill();
            self.ops_count += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn text_with_baseline(
        &mut self,
        x: f64,
        y: f64,
        content: &str,
        font_size: f64,
        max_width: f64,
        weight: TextWeight,
        color: Rgba8,
        align: CanvasTextAlign,
        baseline: CanvasTextBaseline,
    ) -> Result<f64, wasm_bindgen::JsValue> {
        if content.is_empty() || !font_size.is_finite() || font_size < MIN_CANVAS2D_FONT_SIZE {
            return Ok(0.0);
        }
        let font_key = (font_size.to_bits(), weight);
        if self.state.font != Some(font_key) {
            let f = self.styles.font_str(font_size, weight);
            self.ctx.set_font(f);
            self.state.font = Some(font_key);
        }
        self.set_fill(color);
        if self.state.align != Some(align) {
            self.ctx.set_text_align(align.as_str());
            self.state.align = Some(align);
        }
        if self.state.baseline != Some(baseline) {
            self.ctx.set_text_baseline(baseline.as_str());
            self.state.baseline = Some(baseline);
        }
        let drawn_width = if max_width.is_finite() && max_width > 0.0 {
            let measured = self
                .ctx
                .measure_text(content)
                .map(|m| m.width())
                .unwrap_or(0.0);
            if measured <= max_width {
                self.ctx.fill_text(content, x, y)?;
                measured
            } else {
                let truncated = truncate_with_ellipsis(self.ctx, content, max_width);
                let w = self
                    .ctx
                    .measure_text(&truncated)
                    .map(|m| m.width())
                    .unwrap_or(max_width);
                self.ctx.fill_text(&truncated, x, y)?;
                w
            }
        } else {
            self.ctx.fill_text(content, x, y)?;
            self.ctx
                .measure_text(content)
                .map(|m| m.width())
                .unwrap_or(0.0)
        };
        self.ops_count += 1;
        Ok(drawn_width)
    }

    #[allow(clippy::too_many_arguments)]
    fn text(
        &mut self,
        x: f64,
        y: f64,
        content: &str,
        font_size: f64,
        max_width: f64,
        weight: TextWeight,
        color: Rgba8,
        align: CanvasTextAlign,
    ) -> Result<f64, wasm_bindgen::JsValue> {
        self.text_with_baseline(
            x,
            y,
            content,
            font_size,
            max_width,
            weight,
            color,
            align,
            CanvasTextBaseline::Middle,
        )
    }

    fn measure_width(&mut self, content: &str, font_size: f64, weight: TextWeight) -> f64 {
        if content.is_empty() || !font_size.is_finite() || font_size < MIN_CANVAS2D_FONT_SIZE {
            return 0.0;
        }
        let font_key = (font_size.to_bits(), weight);
        if self.state.font != Some(font_key) {
            let f = self.styles.font_str(font_size, weight);
            self.ctx.set_font(f);
            self.state.font = Some(font_key);
        }
        self.ctx
            .measure_text(content)
            .map(|m| m.width())
            .unwrap_or(0.0)
    }

    fn icon(
        &mut self,
        rect: Rect,
        icon: IconKind,
        color: Rgba8,
    ) -> Result<(), wasm_bindgen::JsValue> {
        self.set_fill(color);
        self.set_stroke(color, 1.25, false)?;
        draw_icon_geometry(self.ctx, rect.x, rect.y, rect.w, rect.h, icon)?;
        self.ops_count += 1;
        Ok(())
    }
}

#[cfg(target_arch = "wasm32")]
fn truncate_with_ellipsis(
    ctx: &web_sys::CanvasRenderingContext2d,
    content: &str,
    max_width: f64,
) -> String {
    let ellipsis = "…";
    let ellipsis_w = ctx.measure_text(ellipsis).map(|m| m.width()).unwrap_or(6.0);
    if max_width <= ellipsis_w {
        return ellipsis.to_owned();
    }
    let char_indices: Vec<usize> = content.char_indices().map(|(idx, _)| idx).collect();
    let mut lo = 0usize;
    let mut hi = char_indices.len();
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let byte_end = if mid == char_indices.len() {
            content.len()
        } else {
            char_indices[mid]
        };
        let prefix = &content[..byte_end];
        let w = ctx
            .measure_text(prefix)
            .map(|m| m.width())
            .unwrap_or(max_width);
        if w + ellipsis_w <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let byte_end = if lo == char_indices.len() {
        content.len()
    } else {
        char_indices[lo]
    };
    let mut out = String::with_capacity(byte_end + ellipsis.len());
    out.push_str(&content[..byte_end]);
    out.push_str(ellipsis);
    out
}

/// Executes a [`DrawList`] directly onto a browser
/// [`web_sys::CanvasRenderingContext2d`] using [`CanvasTheme::light`].
///
/// Returns the number of Canvas2D operations executed.
#[cfg(target_arch = "wasm32")]
pub fn execute_draw_list_on_canvas2d(
    ctx: &web_sys::CanvasRenderingContext2d,
    list: &DrawList,
) -> Result<usize, wasm_bindgen::JsValue> {
    execute_draw_list_on_canvas2d_themed(ctx, list, &CanvasTheme::light())
}

/// Executes a [`DrawList`] directly onto a browser
/// [`web_sys::CanvasRenderingContext2d`] using the supplied [`CanvasTheme`],
/// with state deduplication, reused dash arrays, single-path batched grid
/// lines, ellipsis text truncation, multi-line notes, luminance-adaptive card
/// headers, and sub-4px text LOD culling.
///
/// Returns the number of Canvas2D operations executed.
#[cfg(target_arch = "wasm32")]
pub fn execute_draw_list_on_canvas2d_themed(
    ctx: &web_sys::CanvasRenderingContext2d,
    list: &DrawList,
    theme: &CanvasTheme,
) -> Result<usize, wasm_bindgen::JsValue> {
    let (vw, vh) = list.viewport;
    let mut dc = DirectCanvas2d::new(ctx);

    dc.save();
    if vw.is_finite() && vh.is_finite() && vw > 0.0 && vh > 0.0 {
        dc.ctx.clear_rect(0.0, 0.0, vw, vh);
        dc.ops_count += 1;
    }

    // 1. Background fill + batched single-path grid lines.
    dc.fill_rect(Rect::new(0.0, 0.0, vw, vh), theme.canvas_bg);
    if let Some(grid) = &list.background.grid
        && grid.spacing.is_finite()
        && grid.spacing > 0.0
        && vw.is_finite()
        && vh.is_finite()
        && vw > 0.0
        && vh > 0.0
    {
        dc.set_stroke(theme.grid, 1.0, false)?;
        dc.ctx.begin_path();
        let mut x = grid.offset.0.rem_euclid(grid.spacing);
        let mut count = 0;
        while x <= vw && count < MAX_GRID_LINES_PER_AXIS {
            dc.ctx.move_to(x, 0.0);
            dc.ctx.line_to(x, vh);
            x += grid.spacing;
            count += 1;
        }
        let mut y = grid.offset.1.rem_euclid(grid.spacing);
        let mut count = 0;
        while y <= vh && count < MAX_GRID_LINES_PER_AXIS {
            dc.ctx.move_to(0.0, y);
            dc.ctx.line_to(vw, y);
            y += grid.spacing;
            count += 1;
        }
        dc.ctx.stroke();
        dc.ops_count += 1;
    }

    // 2. Areas (tinted fill + crisp border + top-aligned label).
    for area in &list.areas {
        let fill = with_alpha(area.fill, AREA_FILL_ALPHA);
        let border = if area.selected {
            theme.accent
        } else {
            with_alpha(area.border, AREA_BORDER_ALPHA)
        };
        dc.rounded_rect(
            area.rect,
            AREA_RADIUS,
            Some(fill),
            Some((border, if area.selected { 2.0 } else { 1.0 }, area.dragging)),
        )?;
        dc.push_clip(area.rect, AREA_RADIUS);
        let label_max = (area.rect.w - 16.0).max(0.0);
        dc.text_with_baseline(
            area.rect.x + 8.0,
            area.rect.y + 6.0,
            &area.label.content,
            area.label.font_size,
            label_max,
            if area.collapsed {
                TextWeight::Bold
            } else {
                TextWeight::Regular
            },
            theme.ink,
            CanvasTextAlign::Left,
            CanvasTextBaseline::Top,
        )?;
        if area.collapsed {
            dc.icon(
                Rect::new(
                    area.rect.x + area.rect.w - HEADER_ICON_SIZE - 6.0,
                    area.rect.y + 6.0,
                    HEADER_ICON_SIZE,
                    HEADER_ICON_SIZE,
                ),
                IconKind::Collapsed,
                theme.muted_ink,
            )?;
        }
        dc.restore();
    }

    // 3. Edges.
    for edge in &list.edges {
        let dashed = edge.kind != EdgeKind::ForeignKey;
        let color = if edge.selected {
            theme.accent
        } else {
            theme.edge
        };
        let width = if edge.selected {
            edge.width.max(2.0)
        } else {
            edge.width.max(1.25)
        };
        dc.polyline(&edge.polyline, color, width, dashed)?;
        if edge.arrow_end && edge.polyline.len() >= 2 {
            let n = edge.polyline.len();
            dc.arrow(
                edge.polyline[n - 1],
                edge.polyline[n - 2],
                ARROW_SIZE,
                color,
            );
        }
        if let (Some(run), Some(&start)) = (&edge.start_cardinality, edge.polyline.first()) {
            dc.text(
                start.0 + 5.0,
                start.1 - 7.0,
                &run.content,
                run.font_size,
                run.max_width,
                TextWeight::Regular,
                theme.muted_ink,
                CanvasTextAlign::Left,
            )?;
        }
        if let (Some(run), Some(&end)) = (&edge.end_cardinality, edge.polyline.last()) {
            dc.text(
                end.0 - 5.0,
                end.1 - 7.0,
                &run.content,
                run.font_size,
                run.max_width,
                TextWeight::Regular,
                theme.muted_ink,
                CanvasTextAlign::Right,
            )?;
        }
    }

    // 4. Cards.
    for card in &list.cards {
        let border = if card.selected {
            theme.accent
        } else if card.dragging {
            theme.accent
        } else {
            theme.border
        };
        let border_w = if card.selected { 2.0 } else { 1.0 };
        dc.rounded_rect(
            card.frame,
            CARD_RADIUS,
            Some(theme.card_bg),
            Some((border, border_w, card.dragging)),
        )?;
        dc.push_clip(card.frame, CARD_RADIUS);

        let header_bg = if card.accent == Rgba8::NEUTRAL {
            theme.default_header
        } else {
            card.accent
        };
        let header_ink = header_ink_for(header_bg);
        let header_muted = with_alpha(header_ink, 196);
        dc.fill_rect(card.header, header_bg);

        let icon_y = card.header.y + (card.header.h - HEADER_ICON_SIZE).max(0.0) * 0.5;
        dc.icon(
            Rect::new(
                card.header.x + 6.0,
                icon_y,
                HEADER_ICON_SIZE,
                HEADER_ICON_SIZE,
            ),
            entity_kind_icon(card.kind),
            header_ink,
        )?;

        // Lay out right-side header icons first so schema & title never collide with them.
        let mut right_cursor = card.header.x + card.header.w - 6.0;
        if card.locked {
            right_cursor -= HEADER_ICON_SIZE;
            dc.icon(
                Rect::new(right_cursor, icon_y, HEADER_ICON_SIZE, HEADER_ICON_SIZE),
                IconKind::Lock,
                header_muted,
            )?;
            right_cursor -= 4.0;
        }
        if card.has_comment {
            right_cursor -= HEADER_ICON_SIZE;
            dc.icon(
                Rect::new(right_cursor, icon_y, HEADER_ICON_SIZE, HEADER_ICON_SIZE),
                IconKind::Comment,
                header_muted,
            )?;
            right_cursor -= 4.0;
        }

        let title_x = card.header.x + 6.0 + HEADER_ICON_SIZE + 5.0;
        let title_y = card.header.y + card.header.h * 0.5;

        if let Some(schema) = &card.schema {
            let schema_max = ((right_cursor - title_x) * 0.38).clamp(0.0, 96.0);
            if schema_max > 12.0 {
                let drawn_schema_w = dc.text(
                    right_cursor,
                    title_y,
                    &schema.content,
                    schema.font_size,
                    schema_max,
                    TextWeight::Regular,
                    header_muted,
                    CanvasTextAlign::Right,
                )?;
                right_cursor -= drawn_schema_w + 6.0;
            }
        }

        let title_budget = (right_cursor - title_x).max(0.0);
        if title_budget > 4.0 {
            dc.text(
                title_x,
                title_y,
                &card.title.content,
                card.title.font_size,
                title_budget,
                TextWeight::Bold,
                header_ink,
                CanvasTextAlign::Left,
            )?;
        }

        for row in &card.rows {
            // Subtle hairline divider above each row.
            dc.fill_rect(
                Rect::new(row.rect.x, row.rect.y, row.rect.w, 1.0),
                with_alpha(theme.border, 140),
            );
            if row.highlighted {
                dc.fill_rect(row.rect, theme.row_highlight);
            }
            let row_mid_y = row.rect.y + row.rect.h * 0.5;
            let row_text_color = if row.highlighted {
                theme.accent
            } else {
                theme.ink
            };
            let row_type_color = if row.highlighted {
                theme.accent
            } else {
                theme.muted_ink
            };

            // Paint badges first and advance name X past them so badges never overlap text.
            let mut name_x = row.rect.x + 8.0;
            for &(badge, badge_rect) in &row.badges {
                let badge_color = match badge {
                    Badge::PrimaryKey => theme.accent,
                    Badge::ForeignKey => theme.ink,
                    Badge::Unique | Badge::Nullable => theme.muted_ink,
                };
                dc.icon(badge_rect, badge_icon(badge), badge_color)?;
                let badge_right = badge_rect.x + badge_rect.w + 4.0;
                if badge_right > name_x {
                    name_x = badge_right;
                }
            }

            let mut row_right = row.rect.x + row.rect.w - 8.0;
            if row.has_comment {
                let sz = (row.rect.h - 6.0).clamp(6.0, HEADER_ICON_SIZE);
                row_right -= sz;
                dc.icon(
                    Rect::new(row_right, row.rect.y + (row.rect.h - sz) * 0.5, sz, sz),
                    IconKind::Comment,
                    theme.muted_ink,
                )?;
                row_right -= 4.0;
            }

            // Measure and draw right-aligned type text, reserving a clean gutter for column name.
            let avail_row_w = (row_right - name_x).max(0.0);
            let type_max = (avail_row_w * 0.45).max(0.0);
            let raw_type_w = dc.measure_width(
                &row.type_text.content,
                row.type_text.font_size,
                TextWeight::Regular,
            );
            let drawn_type_w = if type_max > 8.0 && !row.type_text.content.is_empty() {
                dc.text(
                    row_right,
                    row_mid_y,
                    &row.type_text.content,
                    row.type_text.font_size,
                    type_max.min(raw_type_w.max(type_max)),
                    TextWeight::Regular,
                    row_type_color,
                    CanvasTextAlign::Right,
                )?
            } else {
                0.0
            };

            let name_budget = (row_right - drawn_type_w - 8.0 - name_x).max(0.0);
            if name_budget > 4.0 {
                dc.text(
                    name_x,
                    row_mid_y,
                    &row.name.content,
                    row.name.font_size,
                    name_budget,
                    if row.highlighted {
                        TextWeight::Bold
                    } else {
                        TextWeight::Regular
                    },
                    row_text_color,
                    CanvasTextAlign::Left,
                )?;
            }
        }
        dc.restore();
    }

    // 5. Ports.
    let r = PORT_HALF_SIZE;
    let d = 2.0 * r;
    for port in &list.ports {
        let fill = if port.highlighted || port.hovered {
            theme.accent
        } else {
            theme.handle_fill
        };
        dc.rounded_rect(
            Rect::new(port.position.0 - r, port.position.1 - r, d, d),
            r,
            Some(fill),
            Some((theme.accent, 1.25, false)),
        )?;
    }

    // 6. Notes (tinted fill + crisp border + multi-line top-aligned text).
    for note in &list.notes {
        let fill = with_alpha(note.fill, NOTE_FILL_ALPHA);
        let border = if note.selected {
            theme.accent
        } else {
            theme.border
        };
        dc.rounded_rect(
            note.rect,
            NOTE_RADIUS,
            Some(fill),
            Some((border, if note.selected { 2.0 } else { 1.0 }, note.dragging)),
        )?;
        dc.push_clip(note.rect, NOTE_RADIUS);
        let pad_x = 8.0;
        let pad_y = 6.0;
        let max_line_w = (note.rect.w - pad_x * 2.0).max(0.0);
        let line_h = (note.text.font_size * 1.35).max(1.0);
        let max_y = note.rect.y + note.rect.h - pad_y;
        let mut cursor_y = note.rect.y + pad_y;
        for line in note.text.content.lines() {
            if cursor_y + line_h * 0.7 > max_y {
                break;
            }
            if !line.is_empty() && max_line_w > 4.0 {
                dc.text_with_baseline(
                    note.rect.x + pad_x,
                    cursor_y,
                    line,
                    note.text.font_size,
                    max_line_w,
                    TextWeight::Regular,
                    theme.ink,
                    CanvasTextAlign::Left,
                    CanvasTextBaseline::Top,
                )?;
            }
            cursor_y += line_h;
        }
        dc.restore();
    }

    // 7. Overlays.
    for overlay in &list.overlays {
        match overlay {
            OverlayDraw::SelectionOutline { rect } => {
                dc.rounded_rect(*rect, CARD_RADIUS, None, Some((theme.accent, 2.0, false)))?;
            }
            OverlayDraw::HoverOutline { rect } => {
                dc.rounded_rect(*rect, CARD_RADIUS, None, Some((theme.hover, 1.5, false)))?;
            }
            OverlayDraw::Marquee { rect } => {
                dc.fill_rect(*rect, theme.marquee_fill);
                dc.stroke_rect(*rect, theme.accent, 1.0, true)?;
            }
            OverlayDraw::ConnectPreview { polyline, color: _ } => {
                dc.polyline(polyline, theme.accent, 1.75, true)?;
                if polyline.len() >= 2 {
                    let n = polyline.len();
                    dc.arrow(polyline[n - 1], polyline[n - 2], ARROW_SIZE, theme.accent);
                }
            }
            OverlayDraw::ConnectTarget { rect } => {
                dc.rounded_rect(*rect, CARD_RADIUS, None, Some((theme.accent, 2.0, false)))?;
            }
            OverlayDraw::DragOutline { rect } => {
                dc.rounded_rect(
                    *rect,
                    CARD_RADIUS,
                    None,
                    Some((with_alpha(theme.accent, 180), 1.5, true)),
                )?;
            }
            OverlayDraw::Handle { rect, handle } => match handle {
                HandleId::Resize { .. } => {
                    dc.rounded_rect(
                        *rect,
                        HANDLE_RADIUS,
                        Some(theme.handle_fill),
                        Some((theme.accent, 1.5, false)),
                    )?;
                }
                HandleId::Waypoint { .. } => {
                    let radius = rect.w.min(rect.h) * 0.5;
                    dc.rounded_rect(
                        *rect,
                        radius,
                        Some(theme.accent),
                        Some((theme.handle_fill, 1.25, false)),
                    )?;
                }
                HandleId::WaypointInsert { .. } => {
                    let radius = rect.w.min(rect.h) * 0.5;
                    dc.rounded_rect(
                        *rect,
                        radius,
                        Some(theme.handle_fill),
                        Some((with_alpha(theme.accent, 200), 1.5, false)),
                    )?;
                }
            },
            OverlayDraw::SnapGuide { from, to } => {
                dc.polyline(&[*from, *to], theme.accent, 1.0, true)?;
            }
            OverlayDraw::RemoteSelection { rect, color } => {
                dc.rounded_rect(*rect, CARD_RADIUS, None, Some((*color, 2.0, false)))?;
            }
            OverlayDraw::RemoteDrag { rect, color, label } => {
                dc.rounded_rect(*rect, CARD_RADIUS, None, Some((*color, 1.5, true)))?;
                dc.text(
                    rect.x + 4.0,
                    rect.y - 4.0,
                    &label.content,
                    label.font_size,
                    label.max_width,
                    TextWeight::Bold,
                    *color,
                    CanvasTextAlign::Left,
                )?;
            }
        }
    }

    // 8. Cursors.
    for cursor in &list.cursors {
        let (x, y) = cursor.position;
        dc.icon(
            Rect::new(x, y, CURSOR_ICON_SIZE, CURSOR_ICON_SIZE),
            IconKind::Cursor,
            cursor.color,
        )?;
        let pill_w = cursor.label.max_width.min(120.0);
        let pill_h = (cursor.label.font_size + 6.0).max(16.0);
        dc.rounded_rect(
            Rect::new(x + 12.0, y + 12.0, pill_w, pill_h),
            3.0,
            Some(cursor.color),
            None,
        )?;
        dc.text(
            x + 16.0,
            y + 12.0 + pill_h * 0.5,
            &cursor.label.content,
            cursor.label.font_size,
            cursor.label.max_width,
            TextWeight::Bold,
            header_ink_for(cursor.color),
            CanvasTextAlign::Left,
        )?;
    }

    dc.restore();
    Ok(dc.ops_count)
}

/// Paints a [`MinimapOverlay`] in the canvas corner using `theme`.
#[cfg(target_arch = "wasm32")]
pub fn draw_minimap_on_canvas2d(
    ctx: &web_sys::CanvasRenderingContext2d,
    minimap: &MinimapOverlay,
    theme: &CanvasTheme,
) -> Result<usize, wasm_bindgen::JsValue> {
    let mut dc = DirectCanvas2d::new(ctx);
    dc.save();
    dc.rounded_rect(
        minimap.frame,
        4.0,
        Some(theme.minimap_bg),
        Some((theme.border, 1.0, false)),
    )?;
    dc.push_clip(minimap.frame, 4.0);
    for card in &minimap.cards {
        let fill = if card.selected {
            theme.accent
        } else if card.color == Rgba8::NEUTRAL {
            theme.muted_ink
        } else {
            card.color
        };
        dc.fill_rect(
            Rect::new(
                card.rect.x,
                card.rect.y,
                card.rect.w.max(2.0),
                card.rect.h.max(2.0),
            ),
            fill,
        );
    }
    dc.fill_rect(minimap.viewport, theme.minimap_viewport_fill);
    dc.stroke_rect(minimap.viewport, theme.accent, 1.25, false)?;
    dc.restore();
    dc.restore();
    Ok(dc.ops_count)
}

/// Replays a [`Canvas2dOp`] buffer onto a browser
/// [`web_sys::CanvasRenderingContext2d`].
#[cfg(target_arch = "wasm32")]
pub fn execute_canvas2d_ops(
    ctx: &web_sys::CanvasRenderingContext2d,
    ops: &[Canvas2dOp],
) -> Result<(), wasm_bindgen::JsValue> {
    let empty_dash: wasm_bindgen::JsValue = js_sys::Array::new().into();
    let default_dash: wasm_bindgen::JsValue = {
        let arr = js_sys::Array::new();
        for seg in DEFAULT_DASH_PATTERN {
            arr.push(&wasm_bindgen::JsValue::from_f64(seg));
        }
        arr.into()
    };

    for op in ops {
        match op {
            Canvas2dOp::Save => ctx.save(),
            Canvas2dOp::Restore => ctx.restore(),
            Canvas2dOp::ClearRect { x, y, w, h } => ctx.clear_rect(*x, *y, *w, *h),
            Canvas2dOp::FillRect { x, y, w, h, color } => {
                ctx.set_fill_style_str(color);
                ctx.fill_rect(*x, *y, *w, *h);
            }
            Canvas2dOp::StrokeRect { x, y, w, h, stroke } => {
                apply_stroke(ctx, stroke, &empty_dash, &default_dash)?;
                ctx.stroke_rect(*x, *y, *w, *h);
            }
            Canvas2dOp::RoundedRect {
                x,
                y,
                w,
                h,
                radius,
                fill,
                stroke,
            } => {
                trace_rounded_rect(ctx, *x, *y, *w, *h, *radius);
                if let Some(fill) = fill {
                    ctx.set_fill_style_str(fill);
                    ctx.fill();
                }
                if let Some(stroke) = stroke {
                    apply_stroke(ctx, stroke, &empty_dash, &default_dash)?;
                    ctx.stroke();
                }
            }
            Canvas2dOp::ClipRoundedRect { x, y, w, h, radius } => {
                trace_rounded_rect(ctx, *x, *y, *w, *h, *radius);
                ctx.clip();
            }
            Canvas2dOp::Polyline { points, stroke } => {
                if let Some((&first, rest)) = points.split_first() {
                    apply_stroke(ctx, stroke, &empty_dash, &default_dash)?;
                    ctx.begin_path();
                    ctx.move_to(first.0, first.1);
                    for &(px, py) in rest {
                        ctx.line_to(px, py);
                    }
                    ctx.stroke();
                }
            }
            Canvas2dOp::Arrow {
                tip,
                from,
                size,
                color,
            } => {
                if let Some((left, right)) = arrow_wings(*tip, *from, *size) {
                    ctx.set_fill_style_str(color);
                    ctx.begin_path();
                    ctx.move_to(tip.0, tip.1);
                    ctx.line_to(left.0, left.1);
                    ctx.line_to(right.0, right.1);
                    ctx.close_path();
                    ctx.fill();
                }
            }
            Canvas2dOp::Text {
                x,
                y,
                content,
                max_width,
                font,
                color,
                align,
                baseline,
            } => {
                ctx.set_font(font);
                ctx.set_fill_style_str(color);
                ctx.set_text_align(align.as_str());
                ctx.set_text_baseline(baseline.as_str());
                if max_width.is_finite() && *max_width > 0.0 {
                    ctx.fill_text_with_max_width(content, *x, *y, *max_width)?;
                } else {
                    ctx.fill_text(content, *x, *y)?;
                }
            }
            Canvas2dOp::Icon {
                x,
                y,
                w,
                h,
                icon,
                color,
            } => {
                ctx.set_fill_style_str(color);
                ctx.set_stroke_style_str(color);
                ctx.set_line_width(1.25);
                ctx.set_line_dash(&empty_dash)?;
                draw_icon_geometry(ctx, *x, *y, *w, *h, *icon)?;
            }
        }
    }
    Ok(())
}

#[cfg(target_arch = "wasm32")]
fn apply_stroke(
    ctx: &web_sys::CanvasRenderingContext2d,
    stroke: &Canvas2dStroke,
    empty_dash: &wasm_bindgen::JsValue,
    default_dash: &wasm_bindgen::JsValue,
) -> Result<(), wasm_bindgen::JsValue> {
    ctx.set_stroke_style_str(&stroke.color);
    ctx.set_line_width(stroke.width);
    if stroke.dash.is_empty() {
        ctx.set_line_dash(empty_dash)
    } else if stroke.dash.as_slice() == DEFAULT_DASH_PATTERN {
        ctx.set_line_dash(default_dash)
    } else {
        let dash_array = js_sys::Array::new();
        for &seg in &stroke.dash {
            dash_array.push(&wasm_bindgen::JsValue::from_f64(seg));
        }
        ctx.set_line_dash(&dash_array.into())
    }
}

#[cfg(target_arch = "wasm32")]
fn trace_rounded_rect(
    ctx: &web_sys::CanvasRenderingContext2d,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    radius: f64,
) {
    let r = radius.max(0.0).min(w * 0.5).min(h * 0.5);
    ctx.begin_path();
    if r <= f64::EPSILON {
        ctx.rect(x, y, w, h);
        return;
    }
    ctx.move_to(x + r, y);
    ctx.line_to(x + w - r, y);
    ctx.quadratic_curve_to(x + w, y, x + w, y + r);
    ctx.line_to(x + w, y + h - r);
    ctx.quadratic_curve_to(x + w, y + h, x + w - r, y + h);
    ctx.line_to(x + r, y + h);
    ctx.quadratic_curve_to(x, y + h, x, y + h - r);
    ctx.line_to(x, y + r);
    ctx.quadratic_curve_to(x, y, x + r, y);
    ctx.close_path();
}

#[cfg(target_arch = "wasm32")]
fn draw_icon_geometry(
    ctx: &web_sys::CanvasRenderingContext2d,
    x: f64,
    y: f64,
    w: f64,
    h: f64,
    icon: IconKind,
) -> Result<(), wasm_bindgen::JsValue> {
    let cx = x + w * 0.5;
    let cy = y + h * 0.5;
    let r = w.min(h) * 0.38;

    match icon {
        IconKind::BadgePrimaryKey => {
            ctx.begin_path();
            ctx.arc(x + w * 0.35, cy, r * 0.65, 0.0, std::f64::consts::TAU)?;
            ctx.fill();
            ctx.begin_path();
            ctx.move_to(x + w * 0.5, cy);
            ctx.line_to(x + w * 0.9, cy);
            ctx.stroke();
        }
        IconKind::BadgeForeignKey => {
            ctx.begin_path();
            ctx.move_to(cx, y + 1.0);
            ctx.line_to(x + w - 1.0, cy);
            ctx.line_to(cx, y + h - 1.0);
            ctx.line_to(x + 1.0, cy);
            ctx.close_path();
            ctx.stroke();
        }
        IconKind::BadgeUnique => {
            ctx.begin_path();
            ctx.arc(cx, cy, r, 0.0, std::f64::consts::TAU)?;
            ctx.fill();
        }
        IconKind::BadgeNullable => {
            ctx.begin_path();
            ctx.arc(cx, cy, r, 0.0, std::f64::consts::TAU)?;
            ctx.stroke();
        }
        IconKind::Cursor => {
            ctx.begin_path();
            ctx.move_to(x, y);
            ctx.line_to(x + w * 0.75, y + h * 0.45);
            ctx.line_to(x + w * 0.35, y + h * 0.85);
            ctx.close_path();
            ctx.fill();
        }
        IconKind::Table
        | IconKind::View
        | IconKind::MaterializedView
        | IconKind::ExternalPlaceholder => {
            ctx.stroke_rect(x + 1.0, y + 1.0, (w - 2.0).max(1.0), (h - 2.0).max(1.0));
            ctx.fill_rect(x + 1.0, y + 1.0, (w - 2.0).max(1.0), (h * 0.3).max(1.0));
        }
        IconKind::Lock | IconKind::Comment | IconKind::Collapsed => {
            ctx.stroke_rect(x + 2.0, y + 2.0, (w - 4.0).max(1.0), (h - 4.0).max(1.0));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_diagram_geometry::route::Side;
    use sqlly_diagram_model::{
        AreaId, ColumnId, EntityId, EntityKind, NoteId, RelationshipId, Rgba8,
    };
    use sqlly_diagram_scene::{
        AreaDraw, BackgroundDraw, Badge, CardDraw, ColumnRowDraw, CursorDraw, DrawList, EdgeDraw,
        EdgeKind, GridDraw, HandleId, NoteDraw, OverlayDraw, PortDraw, Rect, ResizeHandle,
        ResizeTarget, TextRun, build_primitives,
    };
    use uuid::Uuid;

    fn is_valid_css_rgba(s: &str) -> bool {
        let Some(inner) = s.strip_prefix("rgba(").and_then(|v| v.strip_suffix(')')) else {
            return false;
        };
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() != 4 {
            return false;
        }
        let rgb_ok = parts[..3].iter().all(|p| p.parse::<u8>().is_ok());
        let alpha_ok = parts[3]
            .parse::<f64>()
            .is_ok_and(|a| a.is_finite() && (0.0..=1.0).contains(&a));
        rgb_ok && alpha_ok
    }

    fn collect_colors(ops: &[Canvas2dOp]) -> Vec<&str> {
        let mut colors = Vec::new();
        for op in ops {
            match op {
                Canvas2dOp::FillRect { color, .. }
                | Canvas2dOp::Arrow { color, .. }
                | Canvas2dOp::Text { color, .. }
                | Canvas2dOp::Icon { color, .. } => colors.push(color.as_str()),
                Canvas2dOp::StrokeRect { stroke, .. } | Canvas2dOp::Polyline { stroke, .. } => {
                    colors.push(stroke.color.as_str());
                }
                Canvas2dOp::RoundedRect { fill, stroke, .. } => {
                    if let Some(fill) = fill {
                        colors.push(fill.as_str());
                    }
                    if let Some(stroke) = stroke {
                        colors.push(stroke.color.as_str());
                    }
                }
                Canvas2dOp::Save
                | Canvas2dOp::Restore
                | Canvas2dOp::ClearRect { .. }
                | Canvas2dOp::ClipRoundedRect { .. } => {}
            }
        }
        colors
    }

    fn full_sample_draw_list() -> DrawList {
        let area_id = AreaId::new(Uuid::from_u128(1));
        let entity_a = EntityId::new(Uuid::from_u128(2));
        let col_a = ColumnId::new(Uuid::from_u128(4));
        let rel_fk = RelationshipId::new(Uuid::from_u128(5));
        let rel_dep = RelationshipId::new(Uuid::from_u128(6));
        let note_id = NoteId::new(Uuid::from_u128(7));

        DrawList {
            viewport: (800.0, 600.0),
            background: BackgroundDraw {
                fill: Rgba8::new(244, 244, 245, 255),
                grid: Some(GridDraw {
                    spacing: 100.0,
                    offset: (0.0, 0.0),
                    color: Rgba8::new(212, 212, 216, 128),
                }),
            },
            areas: vec![AreaDraw {
                area: area_id,
                rect: Rect::new(10.0, 10.0, 500.0, 300.0),
                fill: Rgba8::new(59, 130, 246, 32),
                border: Rgba8::new(59, 130, 246, 255),
                label: TextRun::new("Core Area", 120.0, 12.0),
                collapsed: false,
                selected: false,
                hovered: false,
                dragging: false,
            }],
            edges: vec![
                EdgeDraw {
                    relationship: rel_fk,
                    polyline: vec![(220.0, 80.0), (340.0, 80.0)],
                    color: Rgba8::new(100, 116, 139, 255),
                    width: 1.5,
                    kind: EdgeKind::ForeignKey,
                    selected: false,
                    hovered: false,
                    arrow_end: true,
                    start_cardinality: Some(TextRun::new("N", 16.0, 10.0)),
                    end_cardinality: Some(TextRun::new("1", 16.0, 10.0)),
                },
                EdgeDraw {
                    relationship: rel_dep,
                    polyline: vec![(220.0, 100.0), (340.0, 100.0)],
                    color: Rgba8::new(148, 163, 184, 200),
                    width: 1.0,
                    kind: EdgeKind::Dependency,
                    selected: false,
                    hovered: false,
                    arrow_end: true,
                    start_cardinality: None,
                    end_cardinality: None,
                },
            ],
            cards: vec![CardDraw {
                entity: entity_a,
                kind: EntityKind::Table,
                frame: Rect::new(40.0, 40.0, 180.0, 88.0),
                header: Rect::new(40.0, 40.0, 180.0, 28.0),
                title: TextRun::new("users", 120.0, 13.0),
                schema: Some(TextRun::new("public", 60.0, 10.0)),
                accent: Rgba8::new(226, 232, 240, 255),
                fill: Rgba8::new(255, 255, 255, 255),
                border: Rgba8::new(128, 128, 128, 255),
                selected: true,
                hovered: false,
                dragging: false,
                collapsed: false,
                locked: false,
                has_comment: true,
                rows: vec![ColumnRowDraw {
                    rect: Rect::new(40.0, 68.0, 180.0, 20.0),
                    name: TextRun::new("id", 80.0, 12.0),
                    type_text: TextRun::new("integer", 60.0, 11.0),
                    badges: vec![(Badge::PrimaryKey, Rect::new(130.0, 73.0, 10.0, 10.0))],
                    highlighted: true,
                    has_comment: false,
                }],
            }],
            ports: vec![PortDraw {
                entity: entity_a,
                column: Some(col_a),
                position: (220.0, 78.0),
                side: Side::Right,
                highlighted: true,
                hovered: false,
            }],
            notes: vec![NoteDraw {
                note: note_id,
                rect: Rect::new(40.0, 200.0, 160.0, 50.0),
                fill: Rgba8::new(254, 249, 195, 255),
                border: Rgba8::new(202, 138, 4, 255),
                text: TextRun::new("Check cascade", 148.0, 11.0),
                selected: false,
                hovered: false,
                dragging: false,
            }],
            overlays: vec![
                OverlayDraw::SelectionOutline {
                    rect: Rect::new(40.0, 40.0, 180.0, 88.0),
                },
                OverlayDraw::Handle {
                    rect: Rect::new(216.0, 124.0, 8.0, 8.0),
                    handle: HandleId::Resize {
                        target: ResizeTarget::Entity(entity_a),
                        handle: ResizeHandle::SouthEast,
                    },
                },
                OverlayDraw::SnapGuide {
                    from: (40.0, 0.0),
                    to: (40.0, 600.0),
                },
                OverlayDraw::RemoteSelection {
                    rect: Rect::new(340.0, 40.0, 180.0, 88.0),
                    color: Rgba8::new(16, 185, 129, 255),
                },
                OverlayDraw::RemoteDrag {
                    rect: Rect::new(360.0, 60.0, 180.0, 88.0),
                    color: Rgba8::new(249, 115, 22, 255),
                    label: TextRun::new("Alice", 60.0, 10.0),
                },
            ],
            cursors: vec![CursorDraw {
                position: (420.0, 140.0),
                color: Rgba8::new(168, 85, 247, 255),
                label: TextRun::new("Bob", 60.0, 10.0),
            }],
        }
    }

    #[test]
    fn direct_draw_list_emission_matches_primitive_pipeline_exactly() {
        let list = full_sample_draw_list();
        let direct = emit_canvas2d_ops(&list);
        let via_primitives = emit_canvas2d_ops_from_primitives(&build_primitives(&list));
        assert_eq!(
            direct, via_primitives,
            "direct DrawList -> Canvas2dOp emission must match build_primitives lowering exactly"
        );
    }

    #[test]
    fn draw_list_translation_is_deterministic_and_complete() {
        let list = full_sample_draw_list();
        let ops_a = emit_canvas2d_ops(&list);
        let ops_b = emit_canvas2d_ops(&list);
        assert_eq!(ops_a, ops_b, "Canvas2dOp emission must be deterministic");

        // Clear + background fill present.
        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::ClearRect {
                x: 0.0,
                y: 0.0,
                w: 800.0,
                h: 600.0
            }
        )));
        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::FillRect {
                x: 0.0,
                y: 0.0,
                w: 800.0,
                h: 600.0,
                ..
            }
        )));

        // Solid FK edge vs dashed dependency edge.
        let fk_solid = ops_a.iter().any(|op| {
            matches!(
                op,
                Canvas2dOp::Polyline { points, stroke }
                    if points == &vec![(220.0, 80.0), (340.0, 80.0)] && stroke.dash.is_empty()
            )
        });
        let dep_dashed = ops_a.iter().any(|op| {
            matches!(
                op,
                Canvas2dOp::Polyline { points, stroke }
                    if points == &vec![(220.0, 100.0), (340.0, 100.0)] && !stroke.dash.is_empty()
            )
        });
        assert!(fk_solid, "FK edge must emit a solid polyline");
        assert!(dep_dashed, "Dependency edge must emit a dashed polyline");

        // Arrowheads emitted for edges.
        assert!(
            ops_a
                .iter()
                .any(|op| matches!(op, Canvas2dOp::Arrow { .. }))
        );

        // Card title, column row, PK badge, note text, remote drag label, remote cursor.
        let has_text = |needle: &str| {
            ops_a
                .iter()
                .any(|op| matches!(op, Canvas2dOp::Text { content, .. } if content == needle))
        };
        assert!(has_text("Core Area"));
        assert!(has_text("users"));
        assert!(has_text("id"));
        assert!(has_text("Check cascade"));
        assert!(has_text("Alice"));
        assert!(has_text("Bob"));

        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::Icon {
                icon: IconKind::BadgePrimaryKey,
                ..
            }
        )));
        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::Icon {
                icon: IconKind::Cursor,
                ..
            }
        )));

        // Overlays: Handle (8x8), SnapGuide (dashed vertical line), RemoteSelection (emerald).
        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::RoundedRect {
                x: 216.0,
                y: 124.0,
                w: 8.0,
                h: 8.0,
                ..
            }
        )));
        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::Polyline { points, stroke }
                if points == &vec![(40.0, 0.0), (40.0, 600.0)] && !stroke.dash.is_empty()
        )));
        assert!(ops_a.iter().any(|op| matches!(
            op,
            Canvas2dOp::RoundedRect {
                x: 340.0,
                y: 40.0,
                stroke: Some(Canvas2dStroke { color, .. }),
                ..
            } if color == "rgba(16, 185, 129, 1)"
        )));
    }

    #[test]
    fn save_restore_pairs_are_balanced_and_colors_are_valid_css_rgba() {
        let list = full_sample_draw_list();
        let ops = emit_canvas2d_ops(&list);

        let mut depth: i32 = 0;
        let mut save_count = 0usize;
        let mut restore_count = 0usize;
        for op in &ops {
            match op {
                Canvas2dOp::Save => {
                    depth += 1;
                    save_count += 1;
                }
                Canvas2dOp::Restore => {
                    depth -= 1;
                    restore_count += 1;
                    assert!(depth >= 0, "Restore without matching Save");
                }
                _ => {}
            }
        }
        assert_eq!(depth, 0, "Save/Restore depth must return to 0");
        assert!(save_count >= 4, "expected outer + clip Save/Restore pairs");
        assert_eq!(save_count, restore_count);

        let colors = collect_colors(&ops);
        assert!(!colors.is_empty());
        for c in colors {
            assert!(is_valid_css_rgba(c), "invalid CSS rgba color: {c}");
        }
    }

    #[test]
    fn z_order_is_preserved_across_all_layers() {
        let list = full_sample_draw_list();
        let ops = emit_canvas2d_ops(&list);

        let idx_bg = ops
            .iter()
            .position(|op| {
                matches!(
                    op,
                    Canvas2dOp::FillRect {
                        w: 800.0,
                        h: 600.0,
                        ..
                    }
                )
            })
            .expect("background");
        let idx_area = ops
            .iter()
            .position(|op| matches!(op, Canvas2dOp::Text { content, .. } if content == "Core Area"))
            .expect("area");
        let idx_edge = ops
            .iter()
            .position(|op| {
                matches!(
                    op,
                    Canvas2dOp::Polyline { points, .. } if points == &vec![(220.0, 80.0), (340.0, 80.0)]
                )
            })
            .expect("edge");
        let idx_card = ops
            .iter()
            .position(|op| matches!(op, Canvas2dOp::Text { content, .. } if content == "users"))
            .expect("card");
        let idx_port = ops
            .iter()
            .position(|op| matches!(op, Canvas2dOp::RoundedRect { w: 7.0, h: 7.0, .. }))
            .expect("port");
        let idx_note = ops
            .iter()
            .position(
                |op| matches!(op, Canvas2dOp::Text { content, .. } if content == "Check cascade"),
            )
            .expect("note");
        let idx_overlay = ops
            .iter()
            .position(|op| matches!(op, Canvas2dOp::Text { content, .. } if content == "Alice"))
            .expect("overlay");
        let idx_cursor = ops
            .iter()
            .position(|op| matches!(op, Canvas2dOp::Text { content, .. } if content == "Bob"))
            .expect("cursor");

        assert!(idx_bg < idx_area, "background before areas");
        assert!(idx_area < idx_edge, "areas before edges");
        assert!(idx_edge < idx_card, "edges before cards");
        assert!(idx_card < idx_port, "cards before ports");
        assert!(idx_port < idx_note, "ports before notes");
        assert!(idx_note < idx_overlay, "notes before overlays");
        assert!(idx_overlay < idx_cursor, "overlays before cursors");
    }

    #[test]
    fn format_rgba_edge_cases() {
        assert_eq!(format_rgba(Rgba8::new(0, 0, 0, 0)), "rgba(0, 0, 0, 0)");
        assert_eq!(
            format_rgba(Rgba8::new(255, 128, 64, 255)),
            "rgba(255, 128, 64, 1)"
        );
        let half = format_rgba(Rgba8::new(10, 20, 30, 128));
        assert!(is_valid_css_rgba(&half), "got {half}");
    }
}
