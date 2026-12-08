//! Immediate-mode canvas painting: edges (arrowheads, self-loops, curved
//! parallel edges, labels by zoom), nodes (per-type colour and shape,
//! selection, keyboard focus, pins, "+ more" badges, missing records,
//! loading rings), the rubber band and the highlighted path.

use std::collections::BTreeSet;

use gpui::{
    App, Bounds, Corners, Edges, Hsla, PaintQuad, Pixels, Point, TextAlign, TextRun, Window, point,
    px, size,
};
use sqlly_intel::graph::studio::export::SvgOptions;
use sqlly_intel::graph::studio::perspective::{NodeShape, Perspective, StyleColor};
use sqlly_intel::graph::studio::scene::SceneStatus;
use sqlly_intel::graph::studio::schema::TypeId;

use super::model::{
    EDGE_LABEL_ZOOM, EdgeGeom, LABEL_MAX_CHARS, NODE_RADIUS, PALETTE_HUES, edge_label_font,
    parse_hex_color, shows_label, truncate_label,
};
use super::view::{CanvasDrag, Inspected, StudioView};
use crate::theme::Theme;

pub(super) struct NodePaint {
    centre: (f32, f32),
    radius: f32,
    fill: Hsla,
    shape: NodeShape,
    label: Option<String>,
    selected: bool,
    focused: bool,
    pinned: bool,
    missing: bool,
    loading: bool,
    dim: bool,
    badge: Option<String>,
}

pub(super) struct EdgePaint {
    geom: EdgeGeom,
    color: Hsla,
    width: f32,
    label: Option<String>,
    dim: bool,
}

pub(super) struct StudioPaint {
    background: Hsla,
    text: Hsla,
    text_dim: Hsla,
    accent: Hsla,
    info: Hsla,
    error: Hsla,
    font_size: f32,
    zoom: f32,
    nodes: Vec<NodePaint>,
    edges: Vec<EdgePaint>,
    band: Option<((f32, f32), (f32, f32))>,
}

/// Whether the app is drawing a dark theme.
fn is_dark() -> bool {
    crate::theme::relative_luminance(Theme::bg()) < 0.35
}

/// The colour of one palette slot, with a lightness that reads on the
/// current theme (G32).
fn slot_color(slot: usize) -> Hsla {
    let hue = PALETTE_HUES[slot % PALETTE_HUES.len()] / 360.0;
    if is_dark() {
        gpui::hsla(hue, 0.55, 0.60, 1.0)
    } else {
        gpui::hsla(hue, 0.62, 0.44, 1.0)
    }
}

/// The stable colour of a node type: the perspective's own `#rrggbb` when
/// set, else its palette slot.
pub(super) fn type_color(perspective: &Perspective, type_id: &TypeId) -> Hsla {
    match perspective.type_color(type_id) {
        StyleColor::Hex(hex) => parse_hex_color(&hex)
            .map(|(r, g, b)| gpui::Rgba { r, g, b, a: 1.0 }.into())
            .unwrap_or_else(|| slot_color(perspective.palette_slot(type_id))),
        StyleColor::Palette(slot) => slot_color(slot),
    }
}

fn hex(c: Hsla) -> String {
    let rgba: gpui::Rgba = c.into();
    let byte = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u8;
    format!(
        "#{:02x}{:02x}{:02x}",
        byte(rgba.r),
        byte(rgba.g),
        byte(rgba.b)
    )
}

/// SVG export colours taken from the current theme, so an export looks
/// like the canvas.
pub(super) fn svg_options(title: Option<String>) -> SvgOptions {
    SvgOptions {
        palette: (0..PALETTE_HUES.len())
            .map(|s| hex(slot_color(s)))
            .collect(),
        background: Some(hex(Theme::bg())),
        text_color: hex(Theme::text()),
        edge_color: hex(Theme::text_dim()),
        title,
        node_radius: NODE_RADIUS,
        ..SvgOptions::default()
    }
}

impl StudioView {
    /// The label painted on an edge, if labels show at this zoom.
    pub(super) fn edge_label(
        &self,
        edge: &sqlly_intel::graph::studio::scene::SceneEdge,
        selected: bool,
        zoom: f32,
    ) -> Option<String> {
        (self.show_edge_labels && (zoom >= EDGE_LABEL_ZOOM || selected)).then(|| {
            let name = self
                .schema
                .edge_type(&edge.type_id)
                .map(|t| t.short_label())
                .unwrap_or_else(|| edge.type_id.to_string());
            truncate_label(&name, LABEL_MAX_CHARS).0
        })
    }

    pub(super) fn build_paint(&self) -> StudioPaint {
        let cam = self.camera;
        let drawn = self.drawn_nodes();
        let edges = self.drawn_edges();
        let loading_from: BTreeSet<String> = self
            .scene
            .expansions()
            .iter()
            .filter(|e| e.status == SceneStatus::Loading)
            .flat_map(|e| e.from.iter().map(|n| n.canonical()))
            .collect();
        // Dimming: a highlighted path wins; otherwise "dim unrelated" keeps
        // the selection and its neighbours bright.
        let bright: Option<(BTreeSet<String>, BTreeSet<String>)> = match &self.highlight {
            Some((n, e)) => Some((n.clone(), e.clone())),
            None if self.dim_unrelated && !self.scene.selection.is_empty() => {
                let mut nodes = self.scene.selection.clone();
                let mut es = BTreeSet::new();
                for k in &self.scene.selection {
                    for e in self.scene.incident_edges(k) {
                        es.insert(e.id.canonical());
                        nodes.insert(e.id.source().canonical());
                        nodes.insert(e.id.target().canonical());
                    }
                }
                Some((nodes, es))
            }
            None => None,
        };
        let hovered_node = match &self.hovered {
            Some((Inspected::Node(k), _)) => Some(k.as_str()),
            _ => None,
        };
        let text_dim = Theme::text_dim();
        let accent = Theme::accent();
        let mut edge_paint = Vec::with_capacity(edges.len());
        for (id, geom) in &edges {
            let Some(edge) = self.scene.edge(id) else {
                continue;
            };
            let selected = self.selected_edges.contains(id);
            let in_path = self.highlight.as_ref().is_some_and(|(_, e)| e.contains(id));
            let style = self.perspective.edge_style(&edge.type_id);
            let base = style
                .color
                .as_deref()
                .and_then(parse_hex_color)
                .map(|(r, g, b)| gpui::Rgba { r, g, b, a: 1.0 }.into())
                .unwrap_or(text_dim);
            let label = self.edge_label(edge, selected, cam.zoom);
            edge_paint.push(EdgePaint {
                geom: geom.map(|p| cam.to_screen(p)),
                color: if selected || in_path { accent } else { base },
                width: if selected || in_path { 2.5 } else { 1.4 },
                label,
                dim: bright.as_ref().is_some_and(|(_, e)| !e.contains(id)),
            });
        }
        let mut node_paint = Vec::with_capacity(drawn.len());
        for (id, pos) in &drawn {
            let Some(node) = self.scene.node(id) else {
                continue;
            };
            let style = self.perspective.node_style(&node.type_id);
            let selected = self.scene.selection.contains(id);
            let focused = self.focus_node.as_deref() == Some(id.as_str());
            let emphasized = selected || focused || hovered_node == Some(id.as_str());
            let label = shows_label(cam.zoom, emphasized).then(|| {
                let text = if node.caption.is_empty() {
                    node.id.display()
                } else {
                    node.caption.clone()
                };
                truncate_label(&text, LABEL_MAX_CHARS).0
            });
            let badge = (!node.omitted.is_empty()).then(|| {
                let more: u64 = node.omitted.values().sum();
                if more > 0 {
                    crate::localization::format(
                        "graph.studio.canvas.more_count",
                        &[("count", more)],
                    )
                } else {
                    crate::localization::text("graph.studio.canvas.more_unknown")
                }
            });
            node_paint.push(NodePaint {
                centre: cam.to_screen(*pos),
                radius: NODE_RADIUS * cam.zoom,
                fill: type_color(&self.perspective, &node.type_id),
                shape: style.shape,
                label,
                selected,
                focused,
                pinned: node.pinned,
                missing: node.missing,
                loading: loading_from.contains(id),
                dim: bright.as_ref().is_some_and(|(n, _)| !n.contains(id)),
                badge,
            });
        }
        let band = match &self.drag {
            CanvasDrag::Band { start, current, .. } => Some((*start, *current)),
            _ => None,
        };
        StudioPaint {
            background: Theme::bg(),
            text: Theme::text(),
            text_dim,
            accent,
            info: Theme::info(),
            error: Theme::error(),
            font_size: Theme::font_size(),
            zoom: cam.zoom,
            nodes: node_paint,
            edges: edge_paint,
            band,
        }
    }
}

const DIM: f32 = 0.18;

fn fill_quad(window: &mut Window, origin: (f32, f32), sz: (f32, f32), color: Hsla, radius: f32) {
    window.paint_quad(PaintQuad {
        bounds: Bounds {
            origin: point(px(origin.0), px(origin.1)),
            size: size(px(sz.0), px(sz.1)),
        },
        background: color.into(),
        border_color: gpui::transparent_black(),
        border_widths: Default::default(),
        corner_radii: Corners::all(px(radius)),
        border_style: Default::default(),
    });
}

fn ring(window: &mut Window, centre: (f32, f32), r: f32, width: f32, color: Hsla) {
    window.paint_quad(PaintQuad {
        bounds: Bounds {
            origin: point(px(centre.0 - r), px(centre.1 - r)),
            size: size(px(r * 2.0), px(r * 2.0)),
        },
        background: gpui::transparent_black().into(),
        border_color: color,
        border_widths: Edges::all(px(width)),
        corner_radii: Corners::all(px(r)),
        border_style: Default::default(),
    });
}

fn polygon(c: (f32, f32), r: f32, sides: usize, rotation: f32) -> Vec<Point<Pixels>> {
    (0..sides)
        .map(|i| {
            let a = rotation + i as f32 / sides as f32 * std::f32::consts::TAU;
            point(px(c.0 + r * a.cos()), px(c.1 + r * a.sin()))
        })
        .collect()
}

pub(super) fn paint_studio(
    p: &StudioPaint,
    bounds: Bounds<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    window.paint_quad(PaintQuad {
        bounds,
        background: p.background.into(),
        border_color: gpui::transparent_black(),
        border_widths: Default::default(),
        corner_radii: Default::default(),
        border_style: Default::default(),
    });
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let at = |q: (f32, f32)| (q.0 + ox, q.1 + oy);
    let text_system = window.text_system().clone();
    let font = Theme::ui_font();
    let shape = |text: &str, color: Hsla, fs: f32| {
        let run = TextRun {
            len: text.len(),
            color,
            font: font.clone(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        text_system.shape_line(text.to_owned().into(), px(fs), &[run], None)
    };
    let label_fs = edge_label_font(p.font_size, p.zoom);

    for e in &p.edges {
        let color = if e.dim { e.color.opacity(DIM) } else { e.color };
        let pts: Vec<Point<Pixels>> = e
            .geom
            .polyline()
            .into_iter()
            .map(|q| {
                let q = at(q);
                point(px(q.0), px(q.1))
            })
            .collect();
        let mut stroke = gpui::PathBuilder::stroke(px(e.width));
        stroke.add_polygon(&pts, false);
        if let Ok(path) = stroke.build() {
            window.paint_path(path, color);
        }
        if let Some((tip, dir)) = e.geom.arrow() {
            let tip = at(tip);
            let len = (9.0 * p.zoom).clamp(5.0, 14.0);
            let half = len * 0.5;
            let base = (tip.0 - dir.0 * len, tip.1 - dir.1 * len);
            let normal = (-dir.1, dir.0);
            let mut head = gpui::PathBuilder::fill();
            head.move_to(point(px(tip.0), px(tip.1)));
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
        if let Some(label) = &e.label {
            let mid = at(e.geom.midpoint());
            let line = shape(
                label,
                if e.dim {
                    p.text_dim.opacity(DIM)
                } else {
                    p.text_dim
                },
                label_fs * 0.9,
            );
            let w = f32::from(line.width);
            fill_quad(
                window,
                (mid.0 - w / 2.0 - 3.0, mid.1 - label_fs * 0.7),
                (w + 6.0, label_fs * 1.4),
                p.background.opacity(0.85),
                3.0,
            );
            let _ = line.paint(
                point(px(mid.0 - w / 2.0), px(mid.1 - label_fs * 0.62)),
                px(label_fs * 1.3),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }

    for n in &p.nodes {
        let c = at(n.centre);
        let r = n.radius.max(2.0);
        let alpha = if n.dim {
            DIM
        } else if n.missing {
            0.45
        } else {
            1.0
        };
        let fill = n.fill.opacity(alpha);
        if n.selected {
            ring(window, c, r + 5.0, 2.5, p.accent.opacity(alpha.max(0.6)));
        }
        if n.focused {
            ring(window, c, r + 9.0, 1.5, p.text.opacity(0.8));
        }
        match n.shape {
            NodeShape::Circle => fill_quad(window, (c.0 - r, c.1 - r), (r * 2.0, r * 2.0), fill, r),
            NodeShape::RoundedRect => fill_quad(
                window,
                (c.0 - r * 1.25, c.1 - r * 0.85),
                (r * 2.5, r * 1.7),
                fill,
                r * 0.35,
            ),
            NodeShape::Diamond | NodeShape::Hexagon => {
                let (sides, rot) = if n.shape == NodeShape::Diamond {
                    (4, 0.0)
                } else {
                    (6, std::f32::consts::FRAC_PI_6)
                };
                let mut path = gpui::PathBuilder::fill();
                path.add_polygon(&polygon(c, r * 1.15, sides, rot), true);
                if let Ok(path) = path.build() {
                    window.paint_path(path, fill);
                }
            }
        }
        if n.missing {
            // A record that no longer exists: dashed outline (G23).
            let mut dash = gpui::PathBuilder::stroke(px(1.5)).dash_array(&[px(4.0), px(3.0)]);
            dash.add_polygon(&polygon(c, r + 2.0, 24, 0.0), true);
            if let Ok(path) = dash.build() {
                window.paint_path(path, p.error);
            }
        }
        if n.loading {
            let mut dash = gpui::PathBuilder::stroke(px(2.0)).dash_array(&[px(5.0), px(4.0)]);
            dash.add_polygon(&polygon(c, r + 3.5, 28, 0.0), true);
            if let Ok(path) = dash.build() {
                window.paint_path(path, p.info);
            }
        }
        if n.pinned {
            let pin_r = (r * 0.22).clamp(2.5, 5.0);
            fill_quad(
                window,
                (c.0 + r * 0.62 - pin_r, c.1 - r * 0.62 - pin_r),
                (pin_r * 2.0, pin_r * 2.0),
                p.text.opacity(alpha),
                pin_r,
            );
        }
        if let Some(badge) = &n.badge {
            let fs = (label_fs * 0.8).max(8.0);
            let line = shape(badge, Theme::ink_on(p.accent), fs);
            let w = f32::from(line.width);
            let origin = (c.0 + r * 0.6, c.1 + r * 0.35);
            fill_quad(
                window,
                origin,
                (w + 8.0, fs * 1.5),
                p.accent.opacity(alpha),
                fs * 0.75,
            );
            let _ = line.paint(
                point(px(origin.0 + 4.0), px(origin.1 + fs * 0.2)),
                px(fs * 1.2),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
        if let Some(label) = &n.label {
            let color = if n.dim { p.text.opacity(DIM) } else { p.text };
            let line = shape(label, color, label_fs);
            let w = f32::from(line.width);
            let y = c.1 + r + 4.0;
            fill_quad(
                window,
                (c.0 - w / 2.0 - 3.0, y),
                (w + 6.0, label_fs * 1.35),
                p.background.opacity(if n.dim { 0.3 } else { 0.75 }),
                3.0,
            );
            let _ = line.paint(
                point(px(c.0 - w / 2.0), px(y)),
                px(label_fs * 1.3),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }

    if let Some((a, b)) = p.band {
        let (a, b) = (at(a), at(b));
        let min = (a.0.min(b.0), a.1.min(b.1));
        let sz = ((a.0 - b.0).abs(), (a.1 - b.1).abs());
        window.paint_quad(PaintQuad {
            bounds: Bounds {
                origin: point(px(min.0), px(min.1)),
                size: size(px(sz.0), px(sz.1)),
            },
            background: p.accent.opacity(0.08).into(),
            border_color: p.accent.opacity(0.7),
            border_widths: Edges::all(px(1.0)),
            corner_radii: Default::default(),
            border_style: Default::default(),
        });
    }
}
