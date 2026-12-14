//! Renderer-neutral draw-list primitives.
//!
//! Everything is expressed in **viewport logical pixels** (the camera transform
//! is already applied): `f64` pairs, `y` growing downward. A renderer (GPUI,
//! Canvas2D, SVG) only paints; it never repeats camera math. Text runs carry
//! content plus a max width and size — truncation and shaping are the
//! renderer's job, so GPUI and browser font metrics may differ while the
//! layout stays stable.
//!
//! # Z-order
//!
//! [`DrawList`] fixes the layer order by section, top to bottom (Spec §9:
//! "Draw area backgrounds, edges, entity cards, notes, selection/handles and
//! remote overlays in order"):
//!
//! `background` < `areas` < `edges` < `cards` < `ports` < `notes` < `overlays`
//! < `cursors`. A renderer that walks the sections in that order — or, better,
//! consumes [`crate::primitive::build_primitives`], which encodes the same
//! order with explicit z values — never lets a card cover a note. Within a
//! section, iteration follows the diagram's `BTreeMap`s (ID order) and the
//! layout's documented `z_order` semantics, so the same inputs always produce
//! the same list.

use sqlly_diagram_geometry::route::Side;
use sqlly_diagram_model::{AreaId, EntityId, EntityKind, NoteId, RelationshipId, Rgba8};

use crate::controller::HandleId;

/// A viewport-space axis-aligned rectangle in logical pixels.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Rect {
    /// Left edge.
    pub x: f64,
    /// Top edge.
    pub y: f64,
    /// Width.
    pub w: f64,
    /// Height.
    pub h: f64,
}

impl Rect {
    /// Builds a rectangle.
    pub const fn new(x: f64, y: f64, w: f64, h: f64) -> Self {
        Rect { x, y, w, h }
    }

    /// True when the point is inside or on the boundary; empty rectangles
    /// contain nothing.
    pub fn contains(self, px: f64, py: f64) -> bool {
        self.w > 0.0
            && self.h > 0.0
            && px >= self.x
            && px <= self.x + self.w
            && py >= self.y
            && py <= self.y + self.h
    }

    /// Grows by `by` on every side.
    pub fn inflate(self, by: f64) -> Self {
        Rect::new(
            self.x - by,
            self.y - by,
            self.w + 2.0 * by,
            self.h + 2.0 * by,
        )
    }
}

/// One line of text: content, a max width (the renderer truncates) and a font
/// size in logical pixels.
#[derive(Clone, PartialEq, Debug)]
pub struct TextRun {
    /// The characters to draw.
    pub content: String,
    /// Horizontal space the run may occupy; the renderer truncates with an
    /// ellipsis when the shaped line is wider.
    pub max_width: f64,
    /// Font size in logical pixels.
    pub font_size: f64,
}

impl TextRun {
    /// Builds a run.
    pub fn new(content: impl Into<String>, max_width: f64, font_size: f64) -> Self {
        TextRun {
            content: content.into(),
            max_width,
            font_size,
        }
    }
}

/// Which badge glyphs a column row carries, drawn as small shapes by the
/// renderer (key, diamond, circle — never raster images).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Badge {
    /// Primary-key member: filled key glyph.
    PrimaryKey,
    /// Foreign-key member: outlined diamond.
    ForeignKey,
    /// Uniqueness (standalone unique constraint or unique index): circle.
    Unique,
    /// Column accepts NULL: hollow ring, dimmed.
    Nullable,
}

/// How an edge renders: solid enforced foreign keys, dashed dependency/logical
/// relations (Spec §9: "style enforced FK vs logical dependency distinctly").
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EdgeKind {
    /// Enforced foreign key: solid stroke with an arrow into the parent.
    ForeignKey,
    /// Dependency: dashed stroke.
    Dependency,
    /// Logical relation: dashed stroke, dimmer.
    Logical,
}

/// One column row inside an expanded entity card.
#[derive(Clone, PartialEq, Debug)]
pub struct ColumnRowDraw {
    /// The row's strip inside the card.
    pub rect: Rect,
    /// Column name.
    pub name: TextRun,
    /// Normalized type text.
    pub type_text: TextRun,
    /// Badge glyphs with their shape rects (drawn left of the type text).
    pub badges: Vec<(Badge, Rect)>,
    /// Whether this row's column is on a selected or hovered relationship
    /// (draw the name and type in the accent color).
    pub highlighted: bool,
    /// The column carries a comment (draw the comment indicator).
    pub has_comment: bool,
}

/// One entity card.
#[derive(Clone, PartialEq, Debug)]
pub struct CardDraw {
    /// The entity.
    pub entity: EntityId,
    /// Table, view, materialized view or external placeholder (drives the
    /// header icon).
    pub kind: EntityKind,
    /// The full card frame.
    pub frame: Rect,
    /// The header strip (title + optional schema badge).
    pub header: Rect,
    /// Entity name.
    pub title: TextRun,
    /// Schema name, when the card shows one.
    pub schema: Option<TextRun>,
    /// Card accent color (the shared layout color, else neutral).
    pub accent: Rgba8,
    /// Card body fill.
    pub fill: Rgba8,
    /// Card border.
    pub border: Rgba8,
    /// In the current selection.
    pub selected: bool,
    /// Under the pointer.
    pub hovered: bool,
    /// Being dragged this frame (elevated + ghost styling).
    pub dragging: bool,
    /// Display mode is compact (header only), independent of LOD.
    pub collapsed: bool,
    /// Locked: drawn normally, never moved by an interaction.
    pub locked: bool,
    /// The entity carries a comment (draw the comment indicator in the header).
    pub has_comment: bool,
    /// Column rows; empty when collapsed or below [`crate::lod::CARD_ROWS_MIN_ZOOM`].
    pub rows: Vec<ColumnRowDraw>,
}

/// One column port: a small hit/draw target on a card edge.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct PortDraw {
    /// Owning entity.
    pub entity: EntityId,
    /// Owning column; `None` for a collapsed card's side anchor.
    pub column: Option<sqlly_diagram_model::ColumnId>,
    /// Viewport position of the port center.
    pub position: (f64, f64),
    /// Card side the port faces (matches the geometry `Port` used for routing).
    pub side: Side,
    /// Drawn as an eligible connect target (a relationship drag is in flight).
    pub highlighted: bool,
    /// Under the pointer.
    pub hovered: bool,
}

/// One relationship edge: an orthogonal polyline with direction markers and
/// cardinality labels.
#[derive(Clone, PartialEq, Debug)]
pub struct EdgeDraw {
    /// The relationship.
    pub relationship: RelationshipId,
    /// Polyline in viewport pixels, first point on the source port, last on
    /// the target port.
    pub polyline: Vec<(f64, f64)>,
    /// Stroke color.
    pub color: Rgba8,
    /// Stroke width.
    pub width: f64,
    /// Edge kind (solid vs dashed rendering).
    pub kind: EdgeKind,
    /// In the current selection.
    pub selected: bool,
    /// Under the pointer.
    pub hovered: bool,
    /// Paint an arrowhead at the final point (into the parent).
    pub arrow_end: bool,
    /// Cardinality label at the first point, at detail zoom.
    pub start_cardinality: Option<TextRun>,
    /// Cardinality label at the last point, at detail zoom.
    pub end_cardinality: Option<TextRun>,
}

/// One area (a named colored region behind everything).
#[derive(Clone, PartialEq, Debug)]
pub struct AreaDraw {
    /// The area.
    pub area: AreaId,
    /// Viewport rectangle.
    pub rect: Rect,
    /// Fill tint (the area color at low alpha — the renderer decides).
    pub fill: Rgba8,
    /// Border color.
    pub border: Rgba8,
    /// Area name, drawn in the rect's top-left.
    pub label: TextRun,
    /// Nested content is collapsed (draw the label chip stronger).
    pub collapsed: bool,
    /// In the current selection.
    pub selected: bool,
    /// Under the pointer.
    pub hovered: bool,
    /// Being dragged this frame (the whole group follows the pointer).
    pub dragging: bool,
}

/// One note box (drawn above entity cards).
#[derive(Clone, PartialEq, Debug)]
pub struct NoteDraw {
    /// The note.
    pub note: NoteId,
    /// Viewport rectangle.
    pub rect: Rect,
    /// Fill tint.
    pub fill: Rgba8,
    /// Border color.
    pub border: Rgba8,
    /// Note text, wrapped by the renderer within the rect.
    pub text: TextRun,
    /// In the current selection.
    pub selected: bool,
    /// Under the pointer.
    pub hovered: bool,
    /// Being dragged or resized this frame.
    pub dragging: bool,
}

/// Background: the canvas fill plus, at detail zoom, the world grid.
#[derive(Clone, PartialEq, Debug)]
pub struct GridDraw {
    /// Grid spacing in viewport pixels: the world spacing times the camera
    /// zoom, so lines scale with zoom (never denser than
    /// [`crate::scene::GRID_MIN_SCREEN_SPACING`] px).
    pub spacing: f64,
    /// Viewport offset of a world-grid line (mod `spacing`), so lines stay
    /// pinned to world coordinates while panning. Lines sit at
    /// `offset.0 + k * spacing` and `offset.1 + k * spacing`.
    pub offset: (f64, f64),
    /// Line color.
    pub color: Rgba8,
}

/// The bottom layer: canvas fill and optional grid.
#[derive(Clone, PartialEq, Debug)]
pub struct BackgroundDraw {
    /// Canvas fill.
    pub fill: Rgba8,
    /// Grid lines, when the zoom shows them.
    pub grid: Option<GridDraw>,
}

impl Default for BackgroundDraw {
    fn default() -> Self {
        BackgroundDraw {
            fill: Rgba8 {
                r: 244,
                g: 244,
                b: 245,
                a: 255,
            },
            grid: None,
        }
    }
}

/// Overlay layer: selection, hover, marquee, handles and in-flight drags, then
/// remote collaborator selection outlines and drag ghosts.
#[derive(Clone, PartialEq, Debug)]
pub enum OverlayDraw {
    /// Selection outline around a card, note or area frame.
    SelectionOutline {
        /// The frame in viewport pixels.
        rect: Rect,
    },
    /// Hover outline around a card, note or area frame.
    HoverOutline {
        /// The frame in viewport pixels.
        rect: Rect,
    },
    /// Active marquee rectangle (renderer dashes it).
    Marquee {
        /// The band's viewport rect.
        rect: Rect,
    },
    /// In-flight port-to-port connection: orthogonal preview polyline.
    ConnectPreview {
        /// From the source port to the pointer.
        polyline: Vec<(f64, f64)>,
        /// Stroke color (neutral; renderers substitute their accent).
        color: Rgba8,
    },
    /// The card a connection would drop onto: highlight its frame.
    ConnectTarget {
        /// The candidate card's frame in viewport pixels.
        rect: Rect,
    },
    /// Drag ghost outline around each dragged frame (the object itself draws
    /// at the ghost position).
    DragOutline {
        /// The dragged frame in viewport pixels.
        rect: Rect,
    },
    /// An interaction handle: a card/note/area resize grip or an edge
    /// waypoint. Sized in screen pixels so it stays grabbable at any zoom.
    Handle {
        /// The grip's viewport rect.
        rect: Rect,
        /// Which handle this is.
        handle: HandleId,
    },
    /// A snapping guide between the dragged object and what it snapped to.
    SnapGuide {
        /// One end, in viewport pixels.
        from: (f64, f64),
        /// The other end, in viewport pixels.
        to: (f64, f64),
    },
    /// A remote collaborator's selection outline, in their presence color.
    RemoteSelection {
        /// The selected card's frame in viewport pixels.
        rect: Rect,
        /// The collaborator's presence color.
        color: Rgba8,
    },
    /// A remote collaborator's drag ghost: the card outline at the position
    /// they are dragging it to, with their name.
    RemoteDrag {
        /// The ghost frame in viewport pixels.
        rect: Rect,
        /// The collaborator's presence color.
        color: Rgba8,
        /// Bounded display name label.
        label: TextRun,
    },
}

/// One remote collaborator's cursor.
#[derive(Clone, PartialEq, Debug)]
pub struct CursorDraw {
    /// Viewport position of the pointer.
    pub position: (f64, f64),
    /// The actor's presence color (derived from the session id).
    pub color: Rgba8,
    /// Bounded display name label next to the pointer.
    pub label: TextRun,
}

/// The frame's complete draw list, in deterministic z-order by section:
/// background < areas < edges < cards < ports < notes < overlays < cursors.
///
/// The field order is the paint order. Notes come after cards so a card can
/// never cover a note.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct DrawList {
    /// Viewport size in logical pixels.
    pub viewport: (f64, f64),
    /// Bottom layer.
    pub background: BackgroundDraw,
    /// Area fills (lowest object layer).
    pub areas: Vec<AreaDraw>,
    /// Relationship edges.
    pub edges: Vec<EdgeDraw>,
    /// Entity cards, back to front.
    pub cards: Vec<CardDraw>,
    /// Column ports and collapsed-card side anchors.
    pub ports: Vec<PortDraw>,
    /// Note boxes, above the cards.
    pub notes: Vec<NoteDraw>,
    /// Selection/hover/marquee/handle/drag overlays, then remote selection
    /// outlines and drag ghosts.
    pub overlays: Vec<OverlayDraw>,
    /// Remote collaborator cursors (top).
    pub cursors: Vec<CursorDraw>,
}

impl DrawList {
    /// True when nothing at all is listed (an empty canvas still carries a
    /// background, so this only holds before the first build).
    pub fn is_empty(&self) -> bool {
        self.areas.is_empty()
            && self.edges.is_empty()
            && self.notes.is_empty()
            && self.cards.is_empty()
            && self.ports.is_empty()
            && self.overlays.is_empty()
            && self.cursors.is_empty()
    }

    /// The renderer-neutral primitive list for this frame (see
    /// [`crate::primitive::build_primitives`]).
    pub fn primitives(&self) -> crate::primitive::PrimitiveList {
        crate::primitive::build_primitives(self)
    }

    /// Consumes this draw list and lowers it into a renderer-neutral
    /// [`crate::primitive::PrimitiveList`] without cloning text runs or edge
    /// polylines.
    pub fn into_primitives(self) -> crate::primitive::PrimitiveList {
        crate::primitive::build_primitives_owned(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_contains_respects_boundaries_and_emptiness() {
        let r = Rect::new(10.0, 20.0, 30.0, 40.0);
        assert!(r.contains(10.0, 20.0));
        assert!(r.contains(40.0, 60.0));
        assert!(!r.contains(40.1, 60.0));
        assert!(!r.contains(9.9, 20.0));
        assert!(!Rect::new(0.0, 0.0, 0.0, 10.0).contains(0.0, 0.0));
    }

    #[test]
    fn rect_inflate_grows_on_every_side() {
        let r = Rect::new(10.0, 20.0, 30.0, 40.0).inflate(5.0);
        assert_eq!(r, Rect::new(5.0, 15.0, 40.0, 50.0));
    }
}
