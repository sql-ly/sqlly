//! Painting the renderer-neutral [`DrawList`] with gpui primitives.
//!
//! Colors come from the global `gpui_component::Theme` (synced by the app's
//! `theme.rs::sync_component_theme`) — the draw list's own `Rgba8`s are
//! canonical *data* colors (entity/area/note tints) and are blended, never
//! used as chrome. Grid, cards, edges and text all read theme tokens here so
//! the canvas never skins a widget or forks a palette.

use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, Bounds, Corners, Edges, Hsla, PaintQuad, PathBuilder, Pixels, ShapedLine, SharedString,
    TextAlign, TextRun, Window, WindowTextSystem, point, px, size,
};
use gpui_component::ActiveTheme;
use sqlly_diagram_model::Rgba8;
use sqlly_diagram_scene::HandleId;
use sqlly_diagram_scene::draw::{
    Badge, CardDraw, ColumnRowDraw, DrawList, EdgeDraw, OverlayDraw, PortDraw,
    TextRun as SceneTextRun,
};

/// Alpha for area fills (the area's own color, tinted well below the cards).
const AREA_FILL_ALPHA: f32 = 0.10;
/// Alpha for area borders.
const AREA_BORDER_ALPHA: f32 = 0.5;
/// Alpha for the note fill tint.
const NOTE_FILL_ALPHA: f32 = 0.25;
/// Stroke width for selection outlines.
const SELECTION_STROKE: f32 = 2.0;
/// Stroke width for hover outlines.
const HOVER_STROKE: f32 = 1.5;
/// Corner radius of cards, logical px.
const CARD_RADIUS: f32 = 6.0;
/// Minimum effective text font size in logical px; smaller text is skipped
/// as an overview LOD optimization.
const MIN_TEXT_FONT_SIZE: f32 = 4.0;
/// Maximum number of cached [`ShapedLine`] entries before clearing.
const MAX_SHAPED_LINE_CACHE_ENTRIES: usize = 4096;
/// Axis-alignment epsilon (logical px) for emitting orthogonal edge quads
/// without Lyon tessellation.
const ORTHO_EPSILON: f64 = 0.01;

/// Style bucket key for [`ShapedLineCache`].
type StyleBucketKey = (u16, u16, u32, bool);

/// Persistent per-canvas cache of shaped text lines keyed by
/// `(font_size_tenths, max_width_px, color_bits, bold)` + text content.
///
/// Cleared automatically when the theme font family changes or when entry
/// count reaches [`MAX_SHAPED_LINE_CACHE_ENTRIES`].
#[derive(Default)]
pub(super) struct ShapedLineCache {
    font_family: SharedString,
    buckets: HashMap<StyleBucketKey, HashMap<String, ShapedLine>>,
    entry_count: usize,
}

impl ShapedLineCache {
    pub(super) fn new() -> Self {
        Self::default()
    }

    fn ensure_font_family(&mut self, family: &SharedString) {
        if self.font_family != *family {
            self.font_family = family.clone();
            self.buckets.clear();
            self.entry_count = 0;
        }
    }

    fn get_or_shape(
        &mut self,
        text_system: &Rc<WindowTextSystem>,
        font: &gpui::Font,
        run: &SceneTextRun,
        color: Hsla,
        bold: bool,
    ) -> Option<&ShapedLine> {
        if run.content.is_empty() {
            return None;
        }
        let font_size_f32 = run.font_size as f32;
        if !font_size_f32.is_finite() || font_size_f32 < MIN_TEXT_FONT_SIZE {
            return None;
        }
        let font_size_tenths = (font_size_f32 * 10.0)
            .round()
            .clamp(0.0, f32::from(u16::MAX)) as u16;
        let max_w = if run.max_width.is_finite() && run.max_width > 0.0 {
            run.max_width as f32
        } else {
            0.0
        };
        let max_width_px = max_w.round().clamp(0.0, f32::from(u16::MAX)) as u16;
        let bucket_key: StyleBucketKey = (font_size_tenths, max_width_px, hsla_bits(color), bold);

        if self
            .buckets
            .get(&bucket_key)
            .is_some_and(|m| m.contains_key(run.content.as_str()))
        {
            return self
                .buckets
                .get(&bucket_key)
                .and_then(|m| m.get(run.content.as_str()));
        }

        if self.entry_count >= MAX_SHAPED_LINE_CACHE_ENTRIES {
            self.buckets.clear();
            self.entry_count = 0;
        }

        let font_size = px(font_size_f32);
        let sanitized: std::borrow::Cow<'_, str> = if run.content.contains(['\n', '\r']) {
            std::borrow::Cow::Owned(run.content.replace(['\r', '\n'], " "))
        } else {
            std::borrow::Cow::Borrowed(run.content.as_str())
        };
        let text = sanitized.as_ref();
        let make_run = |len: usize| TextRun {
            len,
            color,
            font: font.clone(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let shaped = text_system.shape_line(
            text.to_owned().into(),
            font_size,
            &[make_run(text.len())],
            None,
        );
        let shaped = if max_w > 0.0 && f32::from(shaped.width) > max_w {
            let idx = shaped.index_for_x(px(max_w)).unwrap_or(text.len());
            let cut = floor_char_boundary(text, idx);
            text_system.shape_line(
                text[..cut].to_owned().into(),
                font_size,
                &[make_run(cut)],
                None,
            )
        } else {
            shaped
        };

        let bucket = self.buckets.entry(bucket_key).or_default();
        self.entry_count += 1;
        Some(bucket.entry(run.content.clone()).or_insert(shaped))
    }
}

/// Small `Copy` palette hoisted once per frame from `cx.theme()`.
#[derive(Copy, Clone)]
struct PaintPalette {
    background: Hsla,
    border: Hsla,
    foreground: Hsla,
    muted_foreground: Hsla,
    accent: Hsla,
    warning: Hsla,
    link: Hsla,
    success: Hsla,
}

impl PaintPalette {
    fn from_theme(theme: &gpui_component::Theme) -> Self {
        Self {
            background: theme.background,
            border: theme.border,
            foreground: theme.foreground,
            muted_foreground: theme.muted_foreground,
            accent: theme.accent,
            warning: theme.warning,
            link: theme.link,
            success: theme.success,
        }
    }
}

struct PaintCtx<'a> {
    palette: PaintPalette,
    font: gpui::Font,
    text_system: Rc<WindowTextSystem>,
    cache: &'a mut ShapedLineCache,
}

/// Paints the frame. `bounds` is the canvas element's window bounds; draw
/// list coordinates are already canvas-local logical pixels.
pub(super) fn paint_draw_list(
    list: &DrawList,
    bounds: Bounds<Pixels>,
    cache: &mut ShapedLineCache,
    window: &mut Window,
    cx: &mut App,
) {
    let (palette, font_family) = {
        let theme = cx.theme();
        (PaintPalette::from_theme(theme), theme.font_family.clone())
    };
    cache.ensure_font_family(&font_family);
    let mut pctx = PaintCtx {
        palette,
        font: gpui::Font {
            family: font_family,
            ..Default::default()
        },
        text_system: window.text_system().clone(),
        cache,
    };

    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);

    // Background: theme canvas color (the list's fill is a neutral default).
    window.paint_quad(quad(
        bounds,
        pctx.palette.background.into(),
        gpui::transparent_black(),
        0.0,
        0.0,
    ));

    // Grid: hairlines across the viewport, spacing from the list (the
    // coarsening ladder keeps the count bounded).
    if let Some(grid) = &list.background.grid {
        let (vw, vh) = list.viewport;
        let spacing = grid.spacing as f32;
        let (off_x, off_y) = (grid.offset.0 as f32, grid.offset.1 as f32);
        let color = pctx.palette.border.opacity(0.6);
        let mut x = off_x;
        while x <= vw as f32 {
            window.paint_quad(hairline(ox + x, oy, 1.0, vh as f32, color));
            x += spacing;
        }
        let mut y = off_y;
        while y <= vh as f32 {
            window.paint_quad(hairline(ox, oy + y, vw as f32, 1.0, color));
            y += spacing;
        }
    }

    // Areas (single quad for fill + border).
    for area in &list.areas {
        let rect = at(area.rect, ox, oy);
        let border_color = if area.selected {
            pctx.palette.accent
        } else {
            rgba(area.border).opacity(AREA_BORDER_ALPHA)
        };
        window.paint_quad(quad(
            rect,
            rgba(area.fill).opacity(AREA_FILL_ALPHA).into(),
            border_color,
            if area.selected { SELECTION_STROKE } else { 1.0 },
            CARD_RADIUS,
        ));
        let label_color = palette.foreground.opacity(0.9);
        paint_text(
            &mut pctx,
            window,
            cx,
            &area.label,
            (
                f32::from(rect.origin.x) + 6.0,
                f32::from(rect.origin.y) + 4.0,
            ),
            label_color,
        );
    }

    // Edges.
    for edge in &list.edges {
        paint_edge(&mut pctx, window, cx, edge, ox, oy);
    }

    // Notes (single quad for fill + border; multi-line text split cleanly).
    for note in &list.notes {
        let rect = at(note.rect, ox, oy);
        let border_color = if note.selected {
            pctx.palette.accent
        } else {
            pctx.palette.border
        };
        window.paint_quad(quad(
            rect,
            rgba(note.fill).opacity(NOTE_FILL_ALPHA).into(),
            border_color,
            if note.selected { SELECTION_STROKE } else { 1.0 },
            CARD_RADIUS,
        ));
        let pad_x = 8.0_f32;
        let pad_y = 6.0_f32;
        let max_line_w = (f32::from(rect.size.width) - pad_x * 2.0).max(0.0);
        let line_h = ((note.text.font_size as f32) * 1.35).max(1.0);
        let max_y = f32::from(rect.origin.y) + f32::from(rect.size.height) - pad_y;
        let mut cursor_y = f32::from(rect.origin.y) + pad_y;
        for line in note.text.content.lines() {
            if cursor_y + line_h * 0.7 > max_y {
                break;
            }
            if !line.is_empty() {
                let line_run = SceneTextRun {
                    content: line.to_owned(),
                    font_size: note.text.font_size,
                    max_width: f64::from(max_line_w),
                };
                paint_text(
                    &mut pctx,
                    window,
                    cx,
                    &line_run,
                    (f32::from(rect.origin.x) + pad_x, cursor_y),
                    palette.foreground,
                );
            }
            cursor_y += line_h;
        }
    }

    // Cards.
    for card in &list.cards {
        paint_card(&mut pctx, window, cx, card, ox, oy);
    }

    // Ports.
    for port in &list.ports {
        paint_port(window, port, ox, oy, pctx.palette);
    }

    // Overlays.
    for overlay in &list.overlays {
        match overlay {
            OverlayDraw::SelectionOutline { rect } => {
                let rect = at(*rect, ox, oy);
                window.paint_quad(quad(
                    rect,
                    gpui::transparent_black().into(),
                    pctx.palette.accent,
                    SELECTION_STROKE,
                    CARD_RADIUS,
                ));
            }
            OverlayDraw::HoverOutline { rect } => {
                let rect = at(*rect, ox, oy);
                window.paint_quad(quad(
                    rect,
                    gpui::transparent_black().into(),
                    pctx.palette.border,
                    HOVER_STROKE,
                    CARD_RADIUS,
                ));
            }
            OverlayDraw::Marquee { rect } => {
                let rect = at(*rect, ox, oy);
                window.paint_quad(quad(
                    rect,
                    pctx.palette.accent.opacity(0.08).into(),
                    pctx.palette.accent,
                    1.5,
                    0.0,
                ));
            }
            OverlayDraw::ConnectPreview { polyline, color } => {
                paint_polyline(
                    window,
                    polyline,
                    ox,
                    oy,
                    rgba(*color).opacity(0.9),
                    2.0,
                    false,
                );
            }
            OverlayDraw::ConnectTarget { rect } => {
                let rect = at(*rect, ox, oy);
                window.paint_quad(quad(
                    rect,
                    gpui::transparent_black().into(),
                    pctx.palette.accent,
                    2.0,
                    CARD_RADIUS,
                ));
            }
            OverlayDraw::DragOutline { rect } => {
                let rect = at(*rect, ox, oy);
                window.paint_quad(quad(
                    rect,
                    gpui::transparent_black().into(),
                    pctx.palette.accent.opacity(0.6),
                    1.5,
                    CARD_RADIUS,
                ));
            }
            OverlayDraw::Handle { rect, handle } => {
                let rect = at(*rect, ox, oy);
                match handle {
                    HandleId::Resize { .. } => {
                        window.paint_quad(quad(
                            rect,
                            pctx.palette.background.into(),
                            pctx.palette.accent,
                            1.5,
                            2.0,
                        ));
                    }
                    HandleId::Waypoint { .. } => {
                        let r = f32::from(rect.size.width) * 0.5;
                        window.paint_quad(quad(
                            rect,
                            pctx.palette.accent.into(),
                            pctx.palette.background,
                            1.0,
                            r,
                        ));
                    }
                    HandleId::WaypointInsert { .. } => {
                        let r = f32::from(rect.size.width) * 0.5;
                        window.paint_quad(quad(
                            rect,
                            pctx.palette.background.into(),
                            pctx.palette.accent.opacity(0.8),
                            1.5,
                            r,
                        ));
                    }
                }
            }
            OverlayDraw::SnapGuide { from, to } => {
                paint_polyline(
                    window,
                    &[*from, *to],
                    ox,
                    oy,
                    pctx.palette.accent.opacity(0.75),
                    1.0,
                    true,
                );
            }
            OverlayDraw::RemoteSelection { rect, color } => {
                let rect = at(*rect, ox, oy);
                window.paint_quad(quad(
                    rect,
                    gpui::transparent_black().into(),
                    rgba(*color),
                    SELECTION_STROKE,
                    CARD_RADIUS,
                ));
            }
            OverlayDraw::RemoteDrag { rect, color, label } => {
                let rect = at(*rect, ox, oy);
                let color = rgba(*color);
                window.paint_quad(quad(
                    rect,
                    color.opacity(0.10).into(),
                    color.opacity(0.75),
                    1.5,
                    CARD_RADIUS,
                ));
                paint_text(
                    &mut pctx,
                    window,
                    cx,
                    label,
                    (
                        f32::from(rect.origin.x) + 6.0,
                        f32::from(rect.origin.y) + 4.0,
                    ),
                    color,
                );
            }
        }
    }

    // Remote cursors (top layer): arrow + name pill.
    for cursor in &list.cursors {
        let (x, y) = cursor.position;
        let (x, y) = (x as f32 + ox, y as f32 + oy);
        let color = rgba(cursor.color);
        let mut arrow = PathBuilder::fill();
        arrow.move_to(point(px(x), px(y)));
        arrow.line_to(point(px(x + 11.0), px(y + 4.0)));
        arrow.line_to(point(px(x + 4.5), px(y + 4.5)));
        arrow.line_to(point(px(x + 4.0), px(y + 11.0)));
        arrow.close();
        if let Ok(path) = arrow.build() {
            window.paint_path(path, color);
        }
        paint_text(
            &mut pctx,
            window,
            cx,
            &cursor.label,
            (x + 14.0, y + 8.0),
            color,
        );
    }
}

/// One relationship edge: polyline, arrowhead, cardinality labels.
fn paint_edge(
    pctx: &mut PaintCtx<'_>,
    window: &mut Window,
    cx: &mut App,
    edge: &EdgeDraw,
    ox: f32,
    oy: f32,
) {
    let palette = pctx.palette;
    let color = if edge.selected {
        palette.accent
    } else {
        palette.muted_foreground
    };
    let width: f32 = if edge.selected { 2.2 } else { 1.4 };
    let dashed = edge.kind != sqlly_diagram_scene::EdgeKind::ForeignKey;
    paint_polyline(window, &edge.polyline, ox, oy, color, width, dashed);

    if edge.arrow_end
        && let Some((tip, dir)) = arrow_tip(&edge.polyline)
    {
        let (tip_x, tip_y) = (tip.0 as f32 + ox, tip.1 as f32 + oy);
        let len = 9.0;
        let half = len * 0.5;
        let base = (tip_x - dir.0 * len, tip_y - dir.1 * len);
        let normal = (-dir.1, dir.0);
        let mut head = PathBuilder::fill();
        head.move_to(point(px(tip_x), px(tip_y)));
        head.line_to(point(
            px(base.0 + normal.0 * half),
            px(base.1 + normal.1 * half),
        ));
        head.line_to(point(
            px(base.0 - normal.0 * half),
            px(base.1 - normal.1 * half),
        ));
        head.close();
        if let Ok(path) = head.build() {
            window.paint_path(path, color);
        }
    }
    // Cardinality labels sit beside each polyline end, outside the card.
    let ends = [
        (
            &edge.start_cardinality,
            edge.polyline.first(),
            edge.polyline.get(1),
        ),
        (
            &edge.end_cardinality,
            edge.polyline.last(),
            edge.polyline.iter().nth_back(1),
        ),
    ];
    for (label, end, next) in ends {
        if let (Some(label), Some(end), Some(next)) = (label, end, next) {
            let size = label.font_size as f32;
            let width = label.content.chars().count() as f32 * size * 0.6;
            let (x, y) = label_offset(*end, *next, width, size * 1.25);
            paint_text(
                pctx,
                window,
                cx,
                label,
                (end.0 as f32 + ox + x, end.1 as f32 + oy + y),
                palette.muted_foreground,
            );
        }
    }
}

/// Where a label of this size goes, from the line's `end` at a card: on the
/// side the line runs to, as the card would cover it on the other.
fn label_offset(end: (f64, f64), next: (f64, f64), width: f32, height: f32) -> (f32, f32) {
    let (dx, dy) = (next.0 - end.0, next.1 - end.1);
    let sideways = dx.abs() > dy.abs();
    (
        if sideways && dx < 0.0 {
            -8.0 - width
        } else {
            8.0
        },
        if !sideways && dy < 0.0 {
            -4.0 - height
        } else {
            4.0
        },
    )
}

/// High-contrast ink color (light or dark) for text drawn over an accent fill.
fn header_ink_for(accent: Rgba8) -> Hsla {
    let luma =
        (0.299 * f32::from(accent.r) + 0.587 * f32::from(accent.g) + 0.114 * f32::from(accent.b))
            / 255.0;
    if luma > 0.62 {
        gpui::rgb(0x111827).into()
    } else {
        gpui::rgb(0xf8fafc).into()
    }
}

/// One entity card: frame, header strip, title, schema badge and rows.
fn paint_card(
    pctx: &mut PaintCtx<'_>,
    window: &mut Window,
    cx: &mut App,
    card: &CardDraw,
    ox: f32,
    oy: f32,
) {
    let palette = pctx.palette;
    let frame = at(card.frame, ox, oy);
    let accent = rgba(card.accent);
    // Dragged cards get an accent border (elevated); selected cards get their
    // outline from the overlay layer (border width 0 here); the rest a hairline.
    let (border_color, border_width) = if card.selected {
        (gpui::transparent_black(), 0.0)
    } else if card.dragging {
        (palette.accent, 1.0)
    } else {
        (palette.border, 1.0)
    };
    window.paint_quad(quad(
        frame,
        palette.background.into(),
        border_color,
        border_width,
        CARD_RADIUS,
    ));

    // Header strip in the entity's accent color; choose ink by luminance so
    // titles and schema badges stay crisp on every accent in Light and Dark.
    let header = at(card.header, ox, oy);
    window.paint_quad(quad(
        header,
        accent.opacity(0.92).into(),
        gpui::transparent_black(),
        0.0,
        CARD_RADIUS,
    ));
    let header_ink = header_ink_for(card.accent);
    let title_w = paint_text(
        pctx,
        window,
        cx,
        &card.title,
        (
            f32::from(header.origin.x) + 8.0,
            f32::from(header.origin.y) + 4.0,
        ),
        header_ink,
    );
    if let Some(schema) = &card.schema {
        paint_text(
            pctx,
            window,
            cx,
            schema,
            (
                f32::from(header.origin.x) + 8.0 + title_w + 8.0,
                f32::from(header.origin.y) + 6.0,
            ),
            header_ink.opacity(0.78),
        );
    }

    // Rows.
    for row in &card.rows {
        paint_row(pctx, window, cx, row, ox, oy);
    }
}

/// One column row: name, type and badge glyphs.
fn paint_row(
    pctx: &mut PaintCtx<'_>,
    window: &mut Window,
    cx: &mut App,
    row: &ColumnRowDraw,
    ox: f32,
    oy: f32,
) {
    let palette = pctx.palette;
    let rect = at(row.rect, ox, oy);
    // Hairline separator above the row.
    window.paint_quad(hairline(
        f32::from(rect.origin.x),
        f32::from(rect.origin.y),
        f32::from(rect.size.width),
        1.0,
        palette.border.opacity(0.5),
    ));
    let mid_y = f32::from(rect.origin.y) + (f32::from(rect.size.height) - 12.0) / 2.0;
    // Badges first; text starts after them.
    let mut text_x = f32::from(rect.origin.x) + 8.0;
    for (badge, badge_rect) in &row.badges {
        let r = at(*badge_rect, ox, oy);
        paint_badge(window, *badge, r, palette);
        text_x += f32::from(r.size.width) + 4.0;
    }
    // Type text right-aligned within the row: shape first so we know its exact
    // width and can guarantee a clean gutter between the column name and type.
    let type_color = if row.highlighted {
        palette.accent
    } else {
        palette.muted_foreground
    };
    let right_edge = f32::from(rect.origin.x) + f32::from(rect.size.width) - 8.0;
    let mut name_budget = (right_edge - text_x).max(0.0);
    if let Some(shaped) = shape_truncated(pctx, &row.type_text, type_color, false) {
        let type_w = f32::from(shaped.width);
        let type_x = (right_edge - type_w).max(text_x + 24.0);
        name_budget = (type_x - text_x - 8.0).max(0.0);
        let _ = shaped.paint(
            point(px(type_x), px(mid_y)),
            px((row.type_text.font_size as f32) * 1.25),
            TextAlign::Left,
            None,
            window,
            cx,
        );
    }
    if name_budget > 2.0 {
        let mut name_run = row.name.clone();
        name_run.max_width =
            f64::from(name_budget).min(row.name.max_width.max(f64::from(name_budget)));
        paint_text(
            pctx,
            window,
            cx,
            &name_run,
            (text_x, mid_y),
            palette.foreground,
        );
    }
}

/// Badge glyphs as small shapes: filled key diamond (PK), outlined diamond
/// (FK), circle (unique), ring (nullable).
fn paint_badge(window: &mut Window, badge: Badge, rect: Bounds<Pixels>, palette: PaintPalette) {
    let c = (
        f32::from(rect.origin.x) + f32::from(rect.size.width) / 2.0,
        f32::from(rect.origin.y) + f32::from(rect.size.height) / 2.0,
    );
    let r = (f32::from(rect.size.width) / 2.0).max(2.5);
    match badge {
        Badge::PrimaryKey => {
            let mut diamond = PathBuilder::fill();
            diamond.add_polygon(
                &[
                    point(px(c.0), px(c.1 - r)),
                    point(px(c.0 + r), px(c.1)),
                    point(px(c.0), px(c.1 + r)),
                    point(px(c.0 - r), px(c.1)),
                ],
                true,
            );
            if let Ok(path) = diamond.build() {
                window.paint_path(path, palette.warning);
            }
        }
        Badge::ForeignKey => {
            let mut diamond = PathBuilder::stroke(px(1.5));
            diamond.add_polygon(
                &[
                    point(px(c.0), px(c.1 - r)),
                    point(px(c.0 + r), px(c.1)),
                    point(px(c.0), px(c.1 + r)),
                    point(px(c.0 - r), px(c.1)),
                ],
                true,
            );
            if let Ok(path) = diamond.build() {
                window.paint_path(path, palette.link);
            }
        }
        Badge::Unique => {
            window.paint_quad(quad(
                Bounds {
                    origin: point(px(c.0 - r), px(c.1 - r)),
                    size: size(px(r * 2.0), px(r * 2.0)),
                },
                gpui::transparent_black().into(),
                palette.success,
                1.5,
                r,
            ));
        }
        Badge::Nullable => {
            window.paint_quad(quad(
                Bounds {
                    origin: point(px(c.0 - r), px(c.1 - r)),
                    size: size(px(r * 2.0), px(r * 2.0)),
                },
                gpui::transparent_black().into(),
                palette.muted_foreground.opacity(0.6),
                1.0,
                r,
            ));
        }
    }
}

/// One port: a small dot on the card edge; accent when highlighted or hovered.
fn paint_port(window: &mut Window, port: &PortDraw, ox: f32, oy: f32, palette: PaintPalette) {
    let (x, y) = port.position;
    let (x, y) = (x as f32 + ox, y as f32 + oy);
    let r = if port.hovered || port.highlighted {
        3.5
    } else {
        2.5
    };
    let color = if port.highlighted || port.hovered {
        palette.accent
    } else {
        palette.border
    };
    window.paint_quad(quad(
        Bounds {
            origin: point(px(x - r), px(y - r)),
            size: size(px(r * 2.0), px(r * 2.0)),
        },
        color.into(),
        gpui::transparent_black(),
        0.0,
        r,
    ));
}

// ---- helpers ----------------------------------------------------------------

/// Shapes (or fetches from the persistent cache) a scene text run with
/// truncation applied to `run.max_width`. Returns `None` for empty strings or
/// sub-LOD font sizes (`< 4.0` px).
fn shape_truncated<'a>(
    pctx: &'a mut PaintCtx<'_>,
    run: &SceneTextRun,
    color: Hsla,
    bold: bool,
) -> Option<&'a ShapedLine> {
    pctx.cache
        .get_or_shape(&pctx.text_system, &pctx.font, run, color, bold)
}

/// Shapes and paints a scene text run at `position` (canvas-local), returning
/// the shaped width. Truncation to `max_width` happens here (the renderer's
/// job per the scene contract).
fn paint_text(
    pctx: &mut PaintCtx<'_>,
    window: &mut Window,
    cx: &mut App,
    run: &SceneTextRun,
    position: (f32, f32),
    color: Hsla,
) -> f32 {
    let Some(shaped) = shape_truncated(pctx, run, color, false) else {
        return 0.0;
    };
    let width = f32::from(shaped.width);
    let _ = shaped.paint(
        point(px(position.0), px(position.1)),
        px((run.font_size as f32) * 1.25),
        TextAlign::Left,
        None,
        window,
        cx,
    );
    width
}

/// Strokes a polyline; solid orthogonal polylines emit crisp `PaintQuad`
/// rectangles directly (zero allocation, zero Lyon tessellation), while
/// diagonal or dashed polylines stream straight into `PathBuilder::stroke`.
fn paint_polyline(
    window: &mut Window,
    polyline: &[(f64, f64)],
    ox: f32,
    oy: f32,
    color: Hsla,
    width: f32,
    dashed: bool,
) {
    if polyline.len() < 2 {
        return;
    }
    let all_orthogonal = !dashed
        && polyline.windows(2).all(|seg| {
            (seg[0].0 - seg[1].0).abs() < ORTHO_EPSILON
                || (seg[0].1 - seg[1].1).abs() < ORTHO_EPSILON
        });

    if all_orthogonal {
        let half = width * 0.5;
        for seg in polyline.windows(2) {
            let (x0, y0) = (seg[0].0 as f32 + ox, seg[0].1 as f32 + oy);
            let (x1, y1) = (seg[1].0 as f32 + ox, seg[1].1 as f32 + oy);
            if (seg[0].1 - seg[1].1).abs() < ORTHO_EPSILON {
                let min_x = x0.min(x1) - half;
                let span = (x0 - x1).abs() + width;
                window.paint_quad(hairline(min_x, y0 - half, span, width, color));
            } else {
                let min_y = y0.min(y1) - half;
                let span = (y0 - y1).abs() + width;
                window.paint_quad(hairline(x0 - half, min_y, width, span, color));
            }
        }
        return;
    }

    let mut stroke = PathBuilder::stroke(px(width));
    if dashed {
        stroke = stroke.dash_array(&[px(6.0), px(4.0)]);
    }
    let first = polyline[0];
    stroke.move_to(point(px(first.0 as f32 + ox), px(first.1 as f32 + oy)));
    for &(x, y) in &polyline[1..] {
        stroke.line_to(point(px(x as f32 + ox), px(y as f32 + oy)));
    }
    if let Ok(path) = stroke.build() {
        window.paint_path(path, color);
    }
}

/// The tip and unit direction of the polyline's final segment (for arrowheads).
fn arrow_tip(polyline: &[(f64, f64)]) -> Option<((f64, f64), (f32, f32))> {
    let last = polyline.last()?;
    let prev = polyline
        .len()
        .checked_sub(2)
        .and_then(|i| polyline.get(i))?;
    let (dx, dy) = (last.0 - prev.0, last.1 - prev.1);
    let len = (dx * dx + dy * dy).sqrt();
    if len <= f64::EPSILON {
        return None;
    }
    Some(((last.0, last.1), ((dx / len) as f32, (dy / len) as f32)))
}

/// A quad with fill + border at window coordinates.
#[allow(clippy::too_many_arguments)]
pub(super) fn quad(
    bounds: Bounds<Pixels>,
    background: gpui::Background,
    border_color: Hsla,
    border_width: f32,
    radius: f32,
) -> PaintQuad {
    PaintQuad {
        bounds,
        background,
        border_color,
        border_widths: if border_width > 0.0 {
            Edges::all(px(border_width))
        } else {
            Default::default()
        },
        corner_radii: Corners::all(px(radius)),
        border_style: Default::default(),
    }
}

/// A solid axis-aligned rectangle quad with no border or rounding.
fn hairline(x: f32, y: f32, w: f32, h: f32, color: Hsla) -> PaintQuad {
    PaintQuad {
        bounds: Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(h)),
        },
        background: color.into(),
        border_color: gpui::transparent_black(),
        border_widths: Default::default(),
        corner_radii: Default::default(),
        border_style: Default::default(),
    }
}

/// Moves a viewport rect into window coordinates.
pub(super) fn at(rect: sqlly_diagram_scene::Rect, ox: f32, oy: f32) -> Bounds<Pixels> {
    Bounds {
        origin: point(px(rect.x as f32 + ox), px(rect.y as f32 + oy)),
        size: size(px(rect.w as f32), px(rect.h as f32)),
    }
}

/// Converts a canonical `Rgba8` to an `Hsla` (alpha 0 stays transparent).
fn rgba(c: Rgba8) -> Hsla {
    gpui::Rgba {
        r: c.r as f32 / 255.0,
        g: c.g as f32 / 255.0,
        b: c.b as f32 / 255.0,
        a: c.a as f32 / 255.0,
    }
    .into()
}

/// Quantizes an `Hsla` color into packed `0xRRGGBBAA` bits for cache keys.
fn hsla_bits(c: Hsla) -> u32 {
    let rgba: gpui::Rgba = c.into();
    let r = (rgba.r.clamp(0.0, 1.0) * 255.0).round() as u32;
    let g = (rgba.g.clamp(0.0, 1.0) * 255.0).round() as u32;
    let b = (rgba.b.clamp(0.0, 1.0) * 255.0).round() as u32;
    let a = (rgba.a.clamp(0.0, 1.0) * 255.0).round() as u32;
    (r << 24) | (g << 16) | (b << 8) | a
}

/// The nearest char boundary at or before `idx`.
fn floor_char_boundary(text: &str, idx: usize) -> usize {
    if idx >= text.len() {
        return text.len();
    }
    let mut idx = idx;
    while idx > 0 && !text.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

/// Pre-projected minimap primitives in minimap-local logical pixels.
#[derive(Clone, Default)]
pub(super) struct MinimapSnapshot {
    pub areas: Arc<[(sqlly_diagram_scene::Rect, Rgba8)]>,
    pub entities: Arc<[(sqlly_diagram_scene::Rect, bool)]>,
    pub viewport: Option<sqlly_diagram_scene::Rect>,
}

/// Paints the interactive minimap overlay inside `bounds`.
pub(super) fn paint_minimap(
    snapshot: &MinimapSnapshot,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    let (bg, border, accent, muted_fg) = {
        let theme = cx.theme();
        (
            theme.background,
            theme.border,
            theme.accent,
            theme.muted_foreground,
        )
    };
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);

    window.paint_quad(quad(bounds, bg.opacity(0.92).into(), border, 1.0, 6.0));

    for (rect, color) in snapshot.areas.iter() {
        let r = at(*rect, ox, oy);
        window.paint_quad(quad(
            r,
            rgba(*color).opacity(0.18).into(),
            rgba(*color).opacity(0.55),
            1.0,
            2.0,
        ));
    }

    for (rect, selected) in snapshot.entities.iter() {
        let mut r = at(*rect, ox, oy);
        r.size.width = r.size.width.max(px(2.0));
        r.size.height = r.size.height.max(px(2.0));
        let fill = if *selected {
            accent
        } else {
            muted_fg.opacity(0.75)
        };
        window.paint_quad(quad(r, fill.into(), gpui::transparent_black(), 0.0, 1.0));
    }

    if let Some(vp) = snapshot.viewport {
        let r = at(vp, ox, oy);
        window.paint_quad(quad(r, accent.opacity(0.10).into(), accent, 1.5, 2.0));
    }
}

#[cfg(test)]
mod tests {
    use super::label_offset;

    #[test]
    fn a_label_stays_on_the_side_its_line_runs_to() {
        // (next point, the label lies left of the end, and above it)
        for (next, left, above) in [
            ((0.0, -50.0), false, true),
            ((0.0, 50.0), false, false),
            ((-50.0, 0.0), true, false),
            ((50.0, 0.0), false, false),
        ] {
            let (x, y) = label_offset((0.0, 0.0), next, 20.0, 12.0);
            assert_eq!(x + 20.0 < 0.0, left, "{next:?}");
            assert_eq!(x > 0.0, !left, "{next:?}");
            assert_eq!(y + 12.0 < 0.0, above, "{next:?}");
        }
    }
}
