//! Deterministic SVG export from the canonical model (Spec §10, "SVG vector
//! output ... text escaping, no scripts/external URLs").
//!
//! # Geometry source and edge routing
//!
//! Everything drawn comes from the model's `DiagramLayout` — positions,
//! sizes, display modes, entity colors, edge waypoints — plus the records'
//! own rects for areas and notes. Edges render as straight/elbow segments:
//! user-pinned waypoints are followed exactly (straight polyline through the
//! card anchors nearest the first/last waypoint), and an edge without
//! waypoints gets a fixed three-segment orthogonal elbow between the two
//! cards' facing sides (self-loops get a fixed four-segment loop). This is
//! deliberately *not* `sqlly-diagram-geometry::route`: the crate graph fixes
//! io's dependencies at model + protocol, and export should render the
//! user's layout, not re-run the editor's obstacle-avoiding router.
//!
//! # Determinism
//!
//! No RNG, no clock, no environment: the same diagram always renders to the
//! same bytes. Draw order is area rect order, then relationship id order,
//! then entities in `layout.z_order` (stale entries ignored) followed by the
//! remaining entities in id order, then notes. Ids are stable (`entity-`,
//! `relationship-`, `area-`, `note-` followed by the record's UUID). Text is
//! `<text>` elements with XML escaping; no fonts are embedded, no scripts,
//! no external references. The viewBox is the content bounds (entities,
//! edges and their waypoints, areas, notes) plus padding.
//!
//! Entity colors from `layout.entity_colors` tint card headers; every other
//! color is a fixed neutral from this file. A card's column rows are drawn
//! for `DisplayMode::Expanded` (the default when unset) and may overflow a
//! card whose stored size is too small — sizes come from the layout and are
//! not re-measured here.
//!
//! Column rows whose id is missing from `column_data` are skipped (a
//! dangling reference is a validation problem, not an export crash).
//!
//! PNG export is a later wave and slots in beside this module as a
//! native-only raster adapter (scale 1x/2x/4x, size limits, background
//! color; Spec §10) — no raster code ships here.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fmt::{self, Write as _};

use sqlly_diagram_model::{
    Cardinality, Diagram, DisplayMode, EntityId, LogicalPx, Point, Rect, Rgba8, Size,
};

use crate::IoError;

/// Card header height: 24 logical px.
const HEADER_HEIGHT: i64 = 24 * LogicalPx::UNITS_PER_LOGICAL_PX;
/// Column row height: 16 logical px.
const ROW_HEIGHT: i64 = 16 * LogicalPx::UNITS_PER_LOGICAL_PX;
/// Text inset from a card/area edge: 8 logical px.
const CARD_INSET: i64 = 8 * LogicalPx::UNITS_PER_LOGICAL_PX;
/// Baseline drop inside the header band for 12px text: 2 logical px past center.
const BASELINE_DROP: i64 = 2 * LogicalPx::UNITS_PER_LOGICAL_PX;
/// Reach of the self-loop and its standoff from the card: 32 logical px.
const SELF_LOOP_REACH: i64 = 32 * LogicalPx::UNITS_PER_LOGICAL_PX;
/// Vertical standoff above the card for the self-loop: 16 logical px.
const SELF_LOOP_ABOVE: i64 = 16 * LogicalPx::UNITS_PER_LOGICAL_PX;
/// Card corner radius: 6 logical px.
const CORNER_RADIUS: i64 = 6 * LogicalPx::UNITS_PER_LOGICAL_PX;

const FONT_FAMILY: &str = "sans-serif";
const CARD_FILL: &str = "#ffffff";
const CARD_STROKE: &str = "#334155";
const HEADER_TEXT: &str = "#f8fafc";
const ROW_TEXT: &str = "#0f172a";
const ROW_TEXT_MUTED: &str = "#64748b";
const EDGE_STROKE: &str = "#475569";

/// Options for [`export_svg`]; the defaults render everything on a
/// transparent background with 24 logical px of padding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SvgExportOptions {
    /// Padding around the content bounds, in fixed-point units (1/16 px);
    /// the default is 24 logical px.
    pub padding: LogicalPx,
    /// Background fill; `None` (the default) leaves the SVG transparent.
    pub background: Option<Rgba8>,
    /// Render areas. Default: yes.
    pub include_areas: bool,
    /// Render notes. Default: yes.
    pub include_notes: bool,
    /// Attach cardinality markers to relationship ends. Default: yes.
    pub cardinality_markers: bool,
    /// Optional entity selection; when `Some`, exports only the selected
    /// entities and their internal relationships. `None` (the default)
    /// exports all diagram objects.
    pub selection: Option<BTreeSet<EntityId>>,
}

impl Default for SvgExportOptions {
    fn default() -> Self {
        Self {
            padding: LogicalPx(24 * LogicalPx::UNITS_PER_LOGICAL_PX),
            background: None,
            include_areas: true,
            include_notes: true,
            cardinality_markers: true,
            selection: None,
        }
    }
}

/// Prepared SVG scene shared between [`export_svg`] and PNG preflight dimension checks.
pub(crate) struct PreparedSvg<'a> {
    entity_shapes: Vec<EntityShape<'a>>,
    edge_paths: Vec<(&'a sqlly_diagram_model::Relationship, Vec<Point>)>,
    areas: Vec<&'a sqlly_diagram_model::Area>,
    notes: Vec<&'a sqlly_diagram_model::Note>,
    padded: Option<Bounds>,
}

impl<'a> PreparedSvg<'a> {
    pub(crate) fn prepare(
        diagram: &'a Diagram,
        options: &SvgExportOptions,
    ) -> Result<Self, IoError> {
        let layout = &diagram.layout;
        let is_selected = |id: &EntityId| -> bool {
            options
                .selection
                .as_ref()
                .is_none_or(|selected| selected.contains(id))
        };

        // Entities in draw order (z_order first, then remaining ids); positions
        // resolved up front so a missing one fails before any output is built.
        let mut ordered_entities: Vec<&'a sqlly_diagram_model::Entity> =
            Vec::with_capacity(diagram.entities.len());
        let mut placed: HashSet<EntityId> = HashSet::with_capacity(diagram.entities.len());
        for id in &layout.z_order {
            if is_selected(id)
                && let Some(entity) = diagram.entities.get(id)
            {
                placed.insert(*id);
                ordered_entities.push(entity);
            }
        }
        for (id, entity) in &diagram.entities {
            if is_selected(id) && !placed.contains(id) {
                ordered_entities.push(entity);
            }
        }
        let mut entity_shapes = Vec::with_capacity(ordered_entities.len());
        let mut entity_rects: HashMap<EntityId, Rect> =
            HashMap::with_capacity(ordered_entities.len());
        for entity in ordered_entities {
            let position =
                layout
                    .positions
                    .get(&entity.id)
                    .ok_or_else(|| IoError::MissingLayoutPosition {
                        kind: "entity",
                        id: entity.id.to_string(),
                    })?;
            let size = layout
                .sizes
                .get(&entity.id)
                .ok_or_else(|| IoError::MissingLayoutSize {
                    id: entity.id.to_string(),
                })?;
            let color = layout
                .entity_colors
                .get(&entity.id)
                .copied()
                .unwrap_or(Rgba8::NEUTRAL);
            let expanded = layout
                .display_modes
                .get(&entity.id)
                .copied()
                .unwrap_or(DisplayMode::Expanded)
                == DisplayMode::Expanded;
            entity_rects.insert(
                entity.id,
                Rect {
                    origin: *position,
                    size: *size,
                },
            );
            entity_shapes.push(EntityShape {
                entity,
                position: *position,
                size: *size,
                color,
                expanded,
            });
        }

        // Edge polylines, in relationship id order.
        let mut edge_paths = Vec::with_capacity(diagram.relationships.len());
        for relationship in diagram.relationships.values() {
            if !is_selected(&relationship.source_entity)
                || !is_selected(&relationship.target_entity)
            {
                continue;
            }
            edge_paths.push((
                relationship,
                edge_polyline(relationship, diagram, &entity_rects)?,
            ));
        }

        let areas: Vec<&'a sqlly_diagram_model::Area> =
            if options.include_areas && options.selection.is_none() {
                diagram.areas.values().collect()
            } else {
                Vec::new()
            };
        let notes: Vec<&'a sqlly_diagram_model::Note> =
            if options.include_notes && options.selection.is_none() {
                diagram.notes.values().collect()
            } else {
                Vec::new()
            };

        let mut bounds: Option<Bounds> = None;
        for shape in &entity_shapes {
            let rect = Rect {
                origin: shape.position,
                size: shape.size,
            };
            Bounds::grow_rect(&mut bounds, &rect);
        }
        for (_, polyline) in &edge_paths {
            for point in polyline {
                Bounds::grow_point(&mut bounds, point);
            }
        }
        for area in &areas {
            Bounds::grow_rect(&mut bounds, &area.rect);
        }
        for note in &notes {
            Bounds::grow_rect(&mut bounds, &note.rect);
        }
        let padded = bounds.map(|b| b.expand(options.padding));

        Ok(Self {
            entity_shapes,
            edge_paths,
            areas,
            notes,
            padded,
        })
    }

    #[cfg(feature = "png-export")]
    pub(crate) fn dimensions(&self) -> (f64, f64) {
        match self.padded {
            Some(b) => (
                LogicalPx(b.max_x - b.min_x).f64(),
                LogicalPx(b.max_y - b.min_y).f64(),
            ),
            None => (0.0, 0.0),
        }
    }

    pub(crate) fn render(&self, diagram: &Diagram, options: &SvgExportOptions) -> String {
        let Some(padded) = self.padded else {
            return render_empty_svg(diagram, options, Bounds::degenerate());
        };

        let est_cols: usize = self
            .entity_shapes
            .iter()
            .map(|s| {
                if s.expanded {
                    s.entity.columns.len()
                } else {
                    0
                }
            })
            .sum();
        let estimated_bytes = 1024
            + self.entity_shapes.len() * 512
            + est_cols * 128
            + self.edge_paths.len() * 200
            + self.areas.len() * 320
            + self.notes.len() * 320;
        let mut out = String::with_capacity(estimated_bytes);

        write_svg_header(&mut out, diagram, options, padded);

        out.push_str("  <g id=\"areas\">\n");
        for area in &self.areas {
            write_area(&mut out, area);
        }
        out.push_str("  </g>\n");

        out.push_str("  <g id=\"relationships\">\n");
        for (relationship, polyline) in &self.edge_paths {
            write_edge(&mut out, relationship, polyline, options);
        }
        out.push_str("  </g>\n");

        out.push_str("  <g id=\"entities\">\n");
        for shape in &self.entity_shapes {
            write_entity(&mut out, shape);
        }
        out.push_str("  </g>\n");

        out.push_str("  <g id=\"notes\">\n");
        for note in &self.notes {
            write_note(&mut out, note);
        }
        out.push_str("  </g>\n");

        out.push_str("</svg>\n");
        out
    }
}

/// Renders `diagram` to a deterministic SVG document.
///
/// Fails with [`IoError::MissingLayoutPosition`] if an entity (or a
/// relationship endpoint) has no layout position, or
/// [`IoError::MissingLayoutSize`] if an entity has no layout size — export
/// is complete or it fails, it never guesses geometry.
pub fn export_svg(diagram: &Diagram, options: &SvgExportOptions) -> Result<String, IoError> {
    let prepared = PreparedSvg::prepare(diagram, options)?;
    Ok(prepared.render(diagram, options))
}

struct EntityShape<'a> {
    entity: &'a sqlly_diagram_model::Entity,
    position: Point,
    size: Size,
    color: Rgba8,
    expanded: bool,
}

/// Running min/max over drawn geometry.
#[derive(Copy, Clone, Debug)]
struct Bounds {
    min_x: i64,
    min_y: i64,
    max_x: i64,
    max_y: i64,
}

impl Bounds {
    /// Bounds that cover nothing; the empty-diagram viewBox.
    fn degenerate() -> Self {
        Self {
            min_x: 0,
            min_y: 0,
            max_x: 0,
            max_y: 0,
        }
    }

    /// Grows the running bounds to cover `point` (first point seeds them).
    #[inline]
    fn grow_point(slot: &mut Option<Self>, point: &Point) {
        match slot {
            Some(bounds) => {
                bounds.min_x = bounds.min_x.min(point.x.0);
                bounds.min_y = bounds.min_y.min(point.y.0);
                bounds.max_x = bounds.max_x.max(point.x.0);
                bounds.max_y = bounds.max_y.max(point.y.0);
            }
            None => {
                *slot = Some(Self {
                    min_x: point.x.0,
                    min_y: point.y.0,
                    max_x: point.x.0,
                    max_y: point.y.0,
                });
            }
        }
    }

    /// Grows the running bounds to cover every corner of `rect`.
    #[inline]
    fn grow_rect(slot: &mut Option<Self>, rect: &Rect) {
        let x0 = rect.origin.x.0;
        let y0 = rect.origin.y.0;
        let x1 = x0 + rect.size.w.0;
        let y1 = y0 + rect.size.h.0;
        let min_x = x0.min(x1);
        let max_x = x0.max(x1);
        let min_y = y0.min(y1);
        let max_y = y0.max(y1);
        match slot {
            Some(bounds) => {
                bounds.min_x = bounds.min_x.min(min_x);
                bounds.min_y = bounds.min_y.min(min_y);
                bounds.max_x = bounds.max_x.max(max_x);
                bounds.max_y = bounds.max_y.max(max_y);
            }
            None => {
                *slot = Some(Self {
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                });
            }
        }
    }

    /// Expands the bounds by `padding` on every side.
    fn expand(&self, padding: LogicalPx) -> Self {
        Self {
            min_x: self.min_x.saturating_sub(padding.0),
            min_y: self.min_y.saturating_sub(padding.0),
            max_x: self.max_x.saturating_add(padding.0),
            max_y: self.max_y.saturating_add(padding.0),
        }
    }
}

/// The polyline for one relationship: user waypoints when present, the fixed
/// self-loop for same-entity edges, otherwise the fixed elbow.
fn edge_polyline(
    relationship: &sqlly_diagram_model::Relationship,
    diagram: &Diagram,
    entity_rects: &HashMap<EntityId, Rect>,
) -> Result<Vec<Point>, IoError> {
    let layout = &diagram.layout;
    let card_rect = |entity_id: EntityId| -> Result<Rect, IoError> {
        entity_rects
            .get(&entity_id)
            .copied()
            .ok_or_else(|| IoError::MissingLayoutPosition {
                kind: "relationship",
                id: relationship.id.to_string(),
            })
    };

    let waypoints = layout
        .edge_waypoints
        .get(&relationship.id)
        .map(Vec::as_slice)
        .unwrap_or_default();

    let polyline = if !waypoints.is_empty() {
        let source_rect = card_rect(relationship.source_entity)?;
        let target_rect = card_rect(relationship.target_entity)?;
        let mut points = Vec::with_capacity(waypoints.len() + 2);
        points.push(anchor_toward(&source_rect, waypoints[0]));
        points.extend_from_slice(waypoints);
        points.push(anchor_toward(&target_rect, waypoints[waypoints.len() - 1]));
        points
    } else if relationship.source_entity == relationship.target_entity {
        self_loop(&card_rect(relationship.source_entity)?)
    } else {
        let source_rect = card_rect(relationship.source_entity)?;
        let target_rect = card_rect(relationship.target_entity)?;
        elbow(&source_rect, &target_rect)
    };

    Ok(dedupe_points(polyline))
}

/// The fixed self-loop: out of the card's right side, up, over the top and
/// back onto the top-center anchor.
fn self_loop(rect: &Rect) -> Vec<Point> {
    let right = LogicalPx(rect.origin.x.0 + rect.size.w.0);
    let center_y = LogicalPx(rect.origin.y.0 + rect.size.h.0 / 2);
    let center_x = LogicalPx(rect.origin.x.0 + rect.size.w.0 / 2);
    let top = rect.origin.y;
    let over = LogicalPx(top.0 - SELF_LOOP_ABOVE);
    let out = LogicalPx(right.0 + SELF_LOOP_REACH);
    vec![
        Point {
            x: right,
            y: center_y,
        },
        Point {
            x: out,
            y: center_y,
        },
        Point { x: out, y: over },
        Point {
            x: center_x,
            y: over,
        },
        Point {
            x: center_x,
            y: top,
        },
    ]
}

/// The fixed three-segment orthogonal elbow between two cards' facing sides.
fn elbow(source: &Rect, target: &Rect) -> Vec<Point> {
    let source_center = rect_center(source);
    let target_center = rect_center(target);
    let dx = target_center.x.0 - source_center.x.0;
    let dy = target_center.y.0 - source_center.y.0;

    if dx.abs() >= dy.abs() {
        let (start, end) = if dx >= 0 {
            (
                side_center(source, Side::Right),
                side_center(target, Side::Left),
            )
        } else {
            (
                side_center(source, Side::Left),
                side_center(target, Side::Right),
            )
        };
        let mid_x = LogicalPx((start.x.0 + end.x.0) / 2);
        vec![
            start,
            Point {
                x: mid_x,
                y: start.y,
            },
            Point { x: mid_x, y: end.y },
            end,
        ]
    } else {
        let (start, end) = if dy >= 0 {
            (
                side_center(source, Side::Bottom),
                side_center(target, Side::Top),
            )
        } else {
            (
                side_center(source, Side::Top),
                side_center(target, Side::Bottom),
            )
        };
        let mid_y = LogicalPx((start.y.0 + end.y.0) / 2);
        vec![
            start,
            Point {
                x: start.x,
                y: mid_y,
            },
            Point { x: end.x, y: mid_y },
            end,
        ]
    }
}

#[derive(Copy, Clone)]
enum Side {
    Top,
    Bottom,
    Left,
    Right,
}

/// Center point of one side of a rect.
fn side_center(rect: &Rect, side: Side) -> Point {
    let center = rect_center(rect);
    match side {
        Side::Top => Point {
            x: center.x,
            y: rect.origin.y,
        },
        Side::Bottom => Point {
            x: center.x,
            y: LogicalPx(rect.origin.y.0 + rect.size.h.0),
        },
        Side::Left => Point {
            x: rect.origin.x,
            y: center.y,
        },
        Side::Right => Point {
            x: LogicalPx(rect.origin.x.0 + rect.size.w.0),
            y: center.y,
        },
    }
}

fn rect_center(rect: &Rect) -> Point {
    Point {
        x: LogicalPx(rect.origin.x.0 + rect.size.w.0 / 2),
        y: LogicalPx(rect.origin.y.0 + rect.size.h.0 / 2),
    }
}

/// The card anchor whose side faces `target` (axis with the larger delta
/// wins; ties go horizontal).
fn anchor_toward(rect: &Rect, target: Point) -> Point {
    let center = rect_center(rect);
    let dx = (target.x.0 - center.x.0).abs();
    let dy = (target.y.0 - center.y.0).abs();
    if dx >= dy {
        let side = if target.x.0 >= center.x.0 {
            Side::Right
        } else {
            Side::Left
        };
        side_center(rect, side)
    } else {
        let side = if target.y.0 >= center.y.0 {
            Side::Bottom
        } else {
            Side::Top
        };
        side_center(rect, side)
    }
}

/// Drops duplicate consecutive points and points that continue a straight
/// run, so degenerate elbows collapse to clean lines.
fn dedupe_points(points: Vec<Point>) -> Vec<Point> {
    let mut out: Vec<Point> = Vec::with_capacity(points.len());
    for point in points {
        if out.last() == Some(&point) {
            continue;
        }
        if out.len() >= 2 {
            let a = &out[out.len() - 2];
            let b = &out[out.len() - 1];
            if (a.x.0 == b.x.0 && b.x.0 == point.x.0) || (a.y.0 == b.y.0 && b.y.0 == point.y.0) {
                out.pop();
            }
        }
        out.push(point);
    }
    out
}

/// Cardinality markers per path end. Variant names read source:target, so
/// `OneToMany` puts the "many" marker on the source end.
fn cardinality_markers(cardinality: Cardinality) -> (&'static str, &'static str) {
    const ONE: &str = "url(#card-one)";
    const MANY: &str = "url(#card-many)";
    match cardinality {
        Cardinality::OneToOne => (ONE, ONE),
        Cardinality::OneToMany => (ONE, MANY),
        Cardinality::ManyToOne => (MANY, ONE),
        Cardinality::ManyToMany => (MANY, MANY),
    }
}

fn render_empty_svg(diagram: &Diagram, options: &SvgExportOptions, bounds: Bounds) -> String {
    let mut out = String::with_capacity(768);
    write_svg_header(&mut out, diagram, options, bounds);
    out.push_str("</svg>\n");
    out
}

fn write_svg_header(
    out: &mut String,
    diagram: &Diagram,
    options: &SvgExportOptions,
    bounds: Bounds,
) {
    let min_x = SvgNum(LogicalPx(bounds.min_x));
    let min_y = SvgNum(LogicalPx(bounds.min_y));
    let width = SvgNum(LogicalPx(bounds.max_x - bounds.min_x));
    let height = SvgNum(LogicalPx(bounds.max_y - bounds.min_y));

    out.push_str("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    let _ = writeln!(
        out,
        "<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"{min_x} {min_y} {width} {height}\" width=\"{width}\" height=\"{height}\">"
    );
    out.push_str("  <title>");
    write_xml_escaped(out, &diagram.name);
    out.push_str("</title>\n");
    out.push_str("  <defs>\n");
    out.push_str("    <marker id=\"card-one\" viewBox=\"0 0 10 10\" refX=\"1\" refY=\"5\" markerWidth=\"10\" markerHeight=\"10\" orient=\"auto-start-reverse\">\n");
    let _ = writeln!(
        out,
        "      <path d=\"M1,1 L1,9\" fill=\"none\" stroke=\"{EDGE_STROKE}\" stroke-width=\"1.5\"/>"
    );
    out.push_str("    </marker>\n");
    out.push_str("    <marker id=\"card-many\" viewBox=\"0 0 10 10\" refX=\"1\" refY=\"5\" markerWidth=\"10\" markerHeight=\"10\" orient=\"auto-start-reverse\">\n");
    let _ = writeln!(
        out,
        "      <path d=\"M1,5 L9,1 M1,5 L9,5 M1,5 L9,9\" fill=\"none\" stroke=\"{EDGE_STROKE}\" stroke-width=\"1.5\"/>"
    );
    out.push_str("    </marker>\n");
    out.push_str("  </defs>\n");
    if let Some(background) = options.background {
        let _ = writeln!(
            out,
            "  <rect x=\"{min_x}\" y=\"{min_y}\" width=\"{width}\" height=\"{height}\" fill=\"{}\"/>",
            background.to_hex(),
        );
    }
}

/// One entity card streamed directly with final 2/4-space indentation.
fn write_entity(out: &mut String, shape: &EntityShape<'_>) {
    let entity = shape.entity;
    let x = shape.position.x.0;
    let y = shape.position.y.0;
    let w = shape.size.w.0;
    let h = shape.size.h.0;
    let header_fill = shape.color.to_hex();
    let band_height = HEADER_HEIGHT.min(h);
    let radius = CORNER_RADIUS.min(band_height);

    let sx = SvgNum(LogicalPx(x));
    let sy = SvgNum(LogicalPx(y));
    let sw = SvgNum(LogicalPx(w));
    let sh = SvgNum(LogicalPx(h));
    let sright = SvgNum(LogicalPx(x + w));
    let sband_y = SvgNum(LogicalPx(y + band_height));
    let sband_top = SvgNum(LogicalPx(y + radius));
    let sx_plus_r = SvgNum(LogicalPx(x + radius));
    let sx_minus_r = SvgNum(LogicalPx(x + w - radius));
    let srx = SvgNum(LogicalPx(CORNER_RADIUS));
    let text_x = SvgNum(LogicalPx(x + CARD_INSET));
    let title_y = SvgNum(LogicalPx(y + band_height / 2 + BASELINE_DROP));

    let _ = writeln!(out, "  <g id=\"entity-{}\">", entity.id);
    let _ = writeln!(
        out,
        "    <rect x=\"{sx}\" y=\"{sy}\" width=\"{sw}\" height=\"{sh}\" rx=\"{srx}\" fill=\"{CARD_FILL}\" stroke=\"{CARD_STROKE}\" stroke-width=\"1\"/>"
    );
    let _ = writeln!(
        out,
        "    <path d=\"M{sx},{sband_y} L{sx},{sband_top} Q{sx},{sy} {sx_plus_r},{sy} L{sx_minus_r},{sy} Q{sright},{sy} {sright},{sband_top} L{sright},{sband_y} Z\" fill=\"{header_fill}\"/>"
    );
    let _ = write!(
        out,
        "    <text x=\"{text_x}\" y=\"{title_y}\" font-family=\"{FONT_FAMILY}\" font-size=\"12\" font-weight=\"600\" fill=\"{HEADER_TEXT}\">"
    );
    write_xml_escaped(out, &entity.name);
    out.push_str("</text>\n");

    if shape.expanded {
        for (index, column_id) in entity.columns.iter().enumerate() {
            let Some(column) = entity.column_data.get(column_id) else {
                continue;
            };
            let baseline = SvgNum(LogicalPx(
                y + band_height + (index as i64) * ROW_HEIGHT + ROW_HEIGHT * 3 / 4,
            ));
            let fill = if column.nullable {
                ROW_TEXT_MUTED
            } else {
                ROW_TEXT
            };
            let _ = write!(
                out,
                "    <text x=\"{text_x}\" y=\"{baseline}\" font-family=\"{FONT_FAMILY}\" font-size=\"11\" fill=\"{fill}\">"
            );
            write_xml_escaped(out, &column.name);
            out.push_str(": ");
            write_xml_escaped(out, &column.raw_type);
            out.push_str("</text>\n");
        }
    }
    out.push_str("  </g>\n");
}

/// One relationship edge streamed directly with final 2-space indentation.
fn write_edge(
    out: &mut String,
    relationship: &sqlly_diagram_model::Relationship,
    polyline: &[Point],
    options: &SvgExportOptions,
) {
    if polyline.len() < 2 {
        return;
    }
    let _ = write!(out, "  <path id=\"relationship-{}\" d=\"", relationship.id);
    for (index, point) in polyline.iter().enumerate() {
        out.push_str(if index == 0 { "M" } else { " L" });
        let _ = write!(out, "{},{}", SvgNum(point.x), SvgNum(point.y));
    }
    let _ = write!(
        out,
        "\" fill=\"none\" stroke=\"{EDGE_STROKE}\" stroke-width=\"1.5\""
    );
    if options.cardinality_markers {
        let (start, end) = cardinality_markers(relationship.cardinality);
        let _ = write!(out, " marker-start=\"{start}\" marker-end=\"{end}\"");
    }
    out.push_str("/>\n");
}

/// One area streamed directly with final 2/4-space indentation.
fn write_area(out: &mut String, area: &sqlly_diagram_model::Area) {
    let hex = area.color.to_hex();
    let alpha = f64::from(area.color.a) / 255.0;
    let _ = writeln!(out, "  <g id=\"area-{}\">", area.id);
    let _ = writeln!(
        out,
        "    <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"{}\" fill=\"{hex}\" fill-opacity=\"{alpha:.3}\" stroke=\"{hex}\" stroke-dasharray=\"6 3\" stroke-width=\"1\"/>",
        SvgNum(area.rect.origin.x),
        SvgNum(area.rect.origin.y),
        SvgNum(area.rect.size.w),
        SvgNum(area.rect.size.h),
        SvgNum(LogicalPx(CORNER_RADIUS)),
    );
    let _ = write!(
        out,
        "    <text x=\"{}\" y=\"{}\" font-family=\"{FONT_FAMILY}\" font-size=\"12\" font-weight=\"600\" fill=\"{hex}\">",
        SvgNum(LogicalPx(area.rect.origin.x.0 + CARD_INSET)),
        SvgNum(LogicalPx(area.rect.origin.y.0 + CARD_INSET + BASELINE_DROP)),
    );
    write_xml_escaped(out, &area.name);
    out.push_str("</text>\n  </g>\n");
}

/// One note streamed directly with final 2/4-space indentation.
fn write_note(out: &mut String, note: &sqlly_diagram_model::Note) {
    let hex = note.style.color.to_hex();
    let alpha = f64::from(note.style.color.a) / 255.0;
    let font_size = note.style.font_size;
    let line_height = font_size.0 + 4 * LogicalPx::UNITS_PER_LOGICAL_PX;
    let font_size_f64 = font_size.f64();
    let text_x = SvgNum(LogicalPx(note.rect.origin.x.0 + CARD_INSET));

    let _ = writeln!(out, "  <g id=\"note-{}\">", note.id);
    let _ = writeln!(
        out,
        "    <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"{}\" fill=\"{hex}\" fill-opacity=\"{alpha:.3}\" stroke=\"{hex}\" stroke-width=\"1\"/>",
        SvgNum(note.rect.origin.x),
        SvgNum(note.rect.origin.y),
        SvgNum(note.rect.size.w),
        SvgNum(note.rect.size.h),
        SvgNum(LogicalPx(CORNER_RADIUS / 2)),
    );
    for (index, line) in note.text.lines().enumerate() {
        let line_y = SvgNum(LogicalPx(
            note.rect.origin.y.0 + CARD_INSET + font_size.0 + (index as i64) * line_height,
        ));
        let _ = write!(
            out,
            "    <text x=\"{text_x}\" y=\"{line_y}\" font-family=\"{FONT_FAMILY}\" font-size=\"{font_size_f64}\" fill=\"{ROW_TEXT}\">"
        );
        write_xml_escaped(out, line);
        out.push_str("</text>\n");
    }
    out.push_str("  </g>\n");
}

/// Zero-allocation `Display` wrapper formatting fixed-point coordinates
/// byte-identically to `value.f64().to_string()`.
#[derive(Copy, Clone)]
struct SvgNum(LogicalPx);

impl fmt::Display for SvgNum {
    #[inline]
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const SCALE: i64 = LogicalPx::UNITS_PER_LOGICAL_PX;
        let raw = self.0.0;
        if raw % SCALE == 0 {
            let whole = raw / SCALE;
            if whole.abs() < (1i64 << 53) {
                return fmt::Display::fmt(&whole, f);
            }
        }
        fmt::Display::fmt(&self.0.f64(), f)
    }
}

/// Single-pass zero-allocation XML text/attribute escaping.
#[inline]
fn write_xml_escaped(out: &mut String, text: &str) {
    let bytes = text.as_bytes();
    let mut last = 0usize;
    for (i, &b) in bytes.iter().enumerate() {
        let replacement = match b {
            b'&' => "&amp;",
            b'<' => "&lt;",
            b'>' => "&gt;",
            b'"' => "&quot;",
            b'\'' => "&apos;",
            _ => continue,
        };
        if last < i {
            out.push_str(&text[last..i]);
        }
        out.push_str(replacement);
        last = i + 1;
    }
    if last < bytes.len() {
        out.push_str(&text[last..]);
    }
}
