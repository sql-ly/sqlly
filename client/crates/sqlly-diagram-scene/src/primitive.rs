//! Renderer-neutral flat primitive list (Spec §9).
//!
//! Converts a structured [`DrawList`] into a deterministic, z-ordered stream of
//! low-level drawing primitives — rectangles, rounded rectangles, text runs,
//! polylines, arrows, icons and balanced clip regions — each tagged with a
//! stable [`PrimitiveId`] and explicit `z` value.
//!
//! Renderers (GPUI, browser Canvas2D, SVG) can consume [`PrimitiveList`]
//! directly without duplicating layout geometry, layer ordering, or badge/icon
//! classification. Everything is in viewport logical pixels (`y` down).

use sqlly_diagram_geometry::route::Side;
use sqlly_diagram_model::{AreaId, ColumnId, EntityId, EntityKind, NoteId, RelationshipId, Rgba8};

use crate::draw::{
    AreaDraw, Badge, CardDraw, ColumnRowDraw, CursorDraw, DrawList, EdgeDraw, EdgeKind, NoteDraw,
    OverlayDraw, PortDraw, Rect, TextRun,
};

/// Corner radius for area frames, logical px.
pub const AREA_RADIUS: f64 = 8.0;
/// Corner radius for entity cards, logical px.
pub const CARD_RADIUS: f64 = 6.0;
/// Corner radius for note boxes, logical px.
pub const NOTE_RADIUS: f64 = 4.0;
/// Corner radius for interaction handles, logical px.
pub const HANDLE_RADIUS: f64 = 2.0;
/// Half-size of a rendered port marker, logical px.
pub const PORT_HALF_SIZE: f64 = 3.5;
/// Arrowhead length in logical px.
pub const ARROW_SIZE: f64 = 8.0;
/// Icon square side length in card headers, logical px.
pub const HEADER_ICON_SIZE: f64 = 14.0;
/// Cursor glyph bounding box size, logical px.
pub const CURSOR_ICON_SIZE: f64 = 16.0;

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

/// Paint layer in strict back-to-front order (Spec §9).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum Layer {
    /// Canvas fill and world grid.
    Background,
    /// Named area backdrops.
    Areas,
    /// Relationship polylines, arrows and cardinality labels.
    Edges,
    /// Entity cards, headers, icons, rows and badges.
    Cards,
    /// Column ports and collapsed-card side anchors.
    Ports,
    /// Free and anchored note boxes (above cards).
    Notes,
    /// Selection, hover, marquee, handles, snap guides and remote ghosts.
    Overlays,
    /// Remote collaborator cursors (topmost).
    Cursors,
}

impl Layer {
    /// Explicit z-order base for this layer; strictly increasing in paint order.
    pub const fn z_base(self) -> i32 {
        match self {
            Layer::Background => 0,
            Layer::Areas => 100,
            Layer::Edges => 200,
            Layer::Cards => 300,
            Layer::Ports => 400,
            Layer::Notes => 500,
            Layer::Overlays => 600,
            Layer::Cursors => 700,
        }
    }
}

/// Which diagram or scene object emitted a primitive.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum PrimitiveOwner {
    /// Canvas background fill.
    Background,
    /// Background grid lines.
    Grid,
    /// An area box.
    Area(AreaId),
    /// A relationship edge.
    Edge(RelationshipId),
    /// An entity card.
    Card(EntityId),
    /// A column port or collapsed-card side anchor, identified by card side.
    Port(EntityId, Option<ColumnId>, Side),
    /// A note box.
    Note(NoteId),
    /// An overlay item, identified by its index in `DrawList::overlays`.
    Overlay(usize),
    /// A remote cursor, identified by its index in `DrawList::cursors`.
    Cursor(usize),
}

/// Stable, deterministic identity for one emitted primitive within a frame.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub struct PrimitiveId {
    /// Paint layer.
    pub layer: Layer,
    /// Object that produced this primitive.
    pub owner: PrimitiveOwner,
    /// Zero-based sub-primitive index within `owner`.
    pub ordinal: u32,
}

/// Stroke configuration for rectangles, rounded rectangles and polylines.
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Stroke {
    /// Stroke color.
    pub color: Rgba8,
    /// Stroke width in viewport logical pixels.
    pub width: f64,
    /// Whether the stroke is dashed (e.g. dependency/logical edges, marquees).
    pub dashed: bool,
}

/// Horizontal alignment of a text run relative to its origin.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TextAlign {
    /// Origin is the left edge.
    Left,
    /// Origin is the horizontal center.
    Center,
    /// Origin is the right edge.
    Right,
}

/// Font weight hint for a text run.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum TextWeight {
    /// Normal body weight.
    Regular,
    /// Emphasized title or highlighted weight.
    Bold,
}

/// Renderer-neutral icon identifier.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum IconKind {
    /// Base table header glyph.
    Table,
    /// View header glyph.
    View,
    /// Materialized view header glyph.
    MaterializedView,
    /// External placeholder header glyph.
    ExternalPlaceholder,
    /// Primary-key column badge.
    BadgePrimaryKey,
    /// Foreign-key column badge.
    BadgeForeignKey,
    /// Unique column badge.
    BadgeUnique,
    /// Nullable column badge.
    BadgeNullable,
    /// Locked entity indicator.
    Lock,
    /// Entity or column comment indicator.
    Comment,
    /// Collapsed area indicator.
    Collapsed,
    /// Remote collaborator pointer glyph.
    Cursor,
}

/// One geometric or visual drawing instruction in viewport logical pixels.
#[derive(Clone, PartialEq, Debug)]
pub enum Primitive {
    /// Axis-aligned rectangle.
    Rect {
        /// Bounds in viewport pixels.
        rect: Rect,
        /// Optional interior fill.
        fill: Option<Rgba8>,
        /// Optional border stroke.
        stroke: Option<Stroke>,
    },
    /// Axis-aligned rectangle with rounded corners.
    RoundedRect {
        /// Bounds in viewport pixels.
        rect: Rect,
        /// Corner radius in logical pixels.
        radius: f64,
        /// Optional interior fill.
        fill: Option<Rgba8>,
        /// Optional border stroke.
        stroke: Option<Stroke>,
    },
    /// One line of text.
    Text {
        /// Anchor point in viewport pixels (interpreted with `align`).
        origin: (f64, f64),
        /// Text content, max width and font size.
        run: TextRun,
        /// Text foreground color.
        color: Rgba8,
        /// Horizontal alignment relative to `origin`.
        align: TextAlign,
        /// Font weight.
        weight: TextWeight,
    },
    /// Open polyline stroked through `points`.
    Polyline {
        /// Ordered vertices in viewport pixels.
        points: Vec<(f64, f64)>,
        /// Line stroke style.
        stroke: Stroke,
    },
    /// Directional arrowhead marker pointing from `from` into `tip`.
    Arrow {
        /// Arrowhead tip in viewport pixels.
        tip: (f64, f64),
        /// Preceding point establishing the incoming direction.
        from: (f64, f64),
        /// Marker color.
        color: Rgba8,
        /// Marker size in logical pixels.
        size: f64,
    },
    /// Symbolic vector icon fitted into `rect`.
    Icon {
        /// Target bounds in viewport pixels.
        rect: Rect,
        /// Which glyph to draw.
        icon: IconKind,
        /// Foreground tint.
        color: Rgba8,
    },
    /// Pushes a rectangular (optionally rounded) clip region onto the stack.
    /// Every `PushClip` is paired with a matching [`Primitive::PopClip`].
    PushClip {
        /// Clip bounds in viewport pixels.
        rect: Rect,
        /// Corner radius (`0.0` for sharp corners).
        radius: f64,
    },
    /// Pops the most recent clip region pushed by [`Primitive::PushClip`].
    PopClip,
}

/// One z-ordered, identified primitive inside a [`PrimitiveList`].
#[derive(Clone, PartialEq, Debug)]
pub struct PrimitiveItem {
    /// Stable deterministic identity for this primitive.
    pub id: PrimitiveId,
    /// Explicit z-order value (monotonically non-decreasing across the list).
    pub z: i32,
    /// The drawing instruction.
    pub primitive: Primitive,
}

/// The complete flat primitive stream for one frame, in deterministic paint
/// order.
#[derive(Clone, PartialEq, Debug, Default)]
pub struct PrimitiveList {
    /// Viewport size in logical pixels.
    pub viewport: (f64, f64),
    /// Ordered primitives, back to front.
    pub items: Vec<PrimitiveItem>,
}

impl PrimitiveList {
    /// True when no primitives were emitted.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Number of primitives in the stream.
    pub fn len(&self) -> usize {
        self.items.len()
    }
}

/// Estimates the exact/tight primitive count for `list` so `out.items` never
/// reallocates during lowering.
fn estimate_primitive_count(list: &DrawList) -> usize {
    let mut cap = 1; // background rect
    if let Some(grid) = &list.background.grid {
        let (vw, vh) = list.viewport;
        if grid.spacing.is_finite()
            && grid.spacing > 0.0
            && vw.is_finite()
            && vh.is_finite()
            && vw > 0.0
            && vh > 0.0
        {
            let nx = ((vw / grid.spacing).floor() as usize + 1).min(MAX_GRID_LINES_PER_AXIS);
            let ny = ((vh / grid.spacing).floor() as usize + 1).min(MAX_GRID_LINES_PER_AXIS);
            cap += nx + ny;
        }
    }
    cap += list.areas.len() * 5;
    cap += list.edges.len() * 4;
    cap += list.cards.len() * 8;
    for card in &list.cards {
        for row in &card.rows {
            cap +=
                2 + row.badges.len() + usize::from(row.highlighted) + usize::from(row.has_comment);
        }
    }
    cap += list.ports.len();
    cap += list.notes.len() * 4;
    cap += list.overlays.len() * 2;
    cap += list.cursors.len() * 3;
    cap
}

/// Lowers a [`DrawList`] into a deterministic, z-ordered [`PrimitiveList`].
///
/// The paint order matches [`DrawList`]: `background < areas < edges < cards <
/// ports < notes < overlays < cursors`. Every `PushClip` is balanced by a
/// matching `PopClip` within the same owner.
pub fn build_primitives(list: &DrawList) -> PrimitiveList {
    let mut out = PrimitiveList {
        viewport: list.viewport,
        items: Vec::with_capacity(estimate_primitive_count(list)),
    };

    emit_background(list, &mut out);
    for area in &list.areas {
        emit_area(area, area.label.clone(), &mut out);
    }
    for edge in &list.edges {
        emit_edge(
            edge,
            edge.polyline.clone(),
            edge.start_cardinality.clone(),
            edge.end_cardinality.clone(),
            &mut out,
        );
    }
    for card in &list.cards {
        emit_card_borrowed(card, &mut out);
    }
    for port in &list.ports {
        emit_port(port, &mut out);
    }
    for note in &list.notes {
        emit_note(note, note.text.clone(), &mut out);
    }
    for (index, overlay) in list.overlays.iter().enumerate() {
        emit_overlay_borrowed(index, overlay, &mut out);
    }
    for (index, cursor) in list.cursors.iter().enumerate() {
        emit_cursor(index, cursor, cursor.label.clone(), &mut out);
    }

    out
}

/// Consumes a [`DrawList`] and lowers it into a [`PrimitiveList`] without
/// cloning text runs or edge polylines.
pub(crate) fn build_primitives_owned(list: DrawList) -> PrimitiveList {
    let mut out = PrimitiveList {
        viewport: list.viewport,
        items: Vec::with_capacity(estimate_primitive_count(&list)),
    };

    emit_background(&list, &mut out);
    for area in list.areas {
        let AreaDraw {
            area: area_id,
            rect,
            fill,
            border,
            label,
            collapsed,
            selected,
            hovered: _,
            dragging,
        } = area;
        emit_area_parts(
            area_id, rect, fill, border, label, collapsed, selected, dragging, &mut out,
        );
    }
    for edge in list.edges {
        let EdgeDraw {
            relationship,
            polyline,
            color,
            width,
            kind,
            selected: _,
            hovered: _,
            arrow_end,
            start_cardinality,
            end_cardinality,
        } = edge;
        emit_edge_parts(
            relationship,
            polyline,
            color,
            width,
            kind,
            arrow_end,
            start_cardinality,
            end_cardinality,
            &mut out,
        );
    }
    for card in list.cards {
        emit_card_owned(card, &mut out);
    }
    for port in &list.ports {
        emit_port(port, &mut out);
    }
    for note in list.notes {
        let NoteDraw {
            note: note_id,
            rect,
            fill,
            border,
            text,
            selected,
            hovered: _,
            dragging,
        } = note;
        emit_note_parts(
            note_id, rect, fill, border, text, selected, dragging, &mut out,
        );
    }
    for (index, overlay) in list.overlays.into_iter().enumerate() {
        emit_overlay_owned(index, overlay, &mut out);
    }
    for (index, cursor) in list.cursors.into_iter().enumerate() {
        let CursorDraw {
            position,
            color,
            label,
        } = cursor;
        emit_cursor_parts(index, position, color, label, &mut out);
    }

    out
}

/// Helper that tracks the ordinal for one `(Layer, PrimitiveOwner)` emitter.
struct Emitter<'a> {
    out: &'a mut PrimitiveList,
    layer: Layer,
    owner: PrimitiveOwner,
    ordinal: u32,
}

impl<'a> Emitter<'a> {
    fn new(out: &'a mut PrimitiveList, layer: Layer, owner: PrimitiveOwner) -> Self {
        Emitter {
            out,
            layer,
            owner,
            ordinal: 0,
        }
    }

    fn push(&mut self, primitive: Primitive) {
        let ordinal = self.ordinal;
        self.ordinal = self.ordinal.saturating_add(1);
        self.out.items.push(PrimitiveItem {
            id: PrimitiveId {
                layer: self.layer,
                owner: self.owner,
                ordinal,
            },
            z: self.layer.z_base(),
            primitive,
        });
    }
}

fn emit_background(list: &DrawList, out: &mut PrimitiveList) {
    let (vw, vh) = list.viewport;
    let mut bg = Emitter::new(out, Layer::Background, PrimitiveOwner::Background);
    bg.push(Primitive::Rect {
        rect: Rect::new(0.0, 0.0, vw, vh),
        fill: Some(list.background.fill),
        stroke: None,
    });

    if let Some(grid) = &list.background.grid
        && grid.spacing.is_finite()
        && grid.spacing > 0.0
        && vw.is_finite()
        && vh.is_finite()
        && vw > 0.0
        && vh > 0.0
    {
        let mut grid_emit = Emitter::new(out, Layer::Background, PrimitiveOwner::Grid);
        let stroke = Stroke {
            color: grid.color,
            width: 1.0,
            dashed: false,
        };
        let mut x = grid.offset.0.rem_euclid(grid.spacing);
        let mut count = 0;
        while x <= vw && count < MAX_GRID_LINES_PER_AXIS {
            grid_emit.push(Primitive::Polyline {
                points: vec![(x, 0.0), (x, vh)],
                stroke,
            });
            x += grid.spacing;
            count += 1;
        }
        let mut y = grid.offset.1.rem_euclid(grid.spacing);
        let mut count = 0;
        while y <= vh && count < MAX_GRID_LINES_PER_AXIS {
            grid_emit.push(Primitive::Polyline {
                points: vec![(0.0, y), (vw, y)],
                stroke,
            });
            y += grid.spacing;
            count += 1;
        }
    }
}

fn emit_area(area: &AreaDraw, label: TextRun, out: &mut PrimitiveList) {
    emit_area_parts(
        area.area,
        area.rect,
        area.fill,
        area.border,
        label,
        area.collapsed,
        area.selected,
        area.dragging,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_area_parts(
    area_id: AreaId,
    rect: Rect,
    fill: Rgba8,
    border: Rgba8,
    label: TextRun,
    collapsed: bool,
    selected: bool,
    dragging: bool,
    out: &mut PrimitiveList,
) {
    let mut emit = Emitter::new(out, Layer::Areas, PrimitiveOwner::Area(area_id));
    emit.push(Primitive::RoundedRect {
        rect,
        radius: AREA_RADIUS,
        fill: Some(fill),
        stroke: Some(Stroke {
            color: border,
            width: if selected { 2.0 } else { 1.0 },
            dashed: dragging,
        }),
    });
    emit.push(Primitive::PushClip {
        rect,
        radius: AREA_RADIUS,
    });
    emit.push(Primitive::Text {
        origin: (rect.x + 8.0, rect.y + 6.0),
        run: label,
        color: border,
        align: TextAlign::Left,
        weight: if collapsed {
            TextWeight::Bold
        } else {
            TextWeight::Regular
        },
    });
    if collapsed {
        emit.push(Primitive::Icon {
            rect: Rect::new(
                rect.x + rect.w - HEADER_ICON_SIZE - 6.0,
                rect.y + 6.0,
                HEADER_ICON_SIZE,
                HEADER_ICON_SIZE,
            ),
            icon: IconKind::Collapsed,
            color: border,
        });
    }
    emit.push(Primitive::PopClip);
}

fn emit_edge(
    edge: &EdgeDraw,
    polyline: Vec<(f64, f64)>,
    start_cardinality: Option<TextRun>,
    end_cardinality: Option<TextRun>,
    out: &mut PrimitiveList,
) {
    emit_edge_parts(
        edge.relationship,
        polyline,
        edge.color,
        edge.width,
        edge.kind,
        edge.arrow_end,
        start_cardinality,
        end_cardinality,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_edge_parts(
    relationship: RelationshipId,
    polyline: Vec<(f64, f64)>,
    color: Rgba8,
    width: f64,
    kind: EdgeKind,
    arrow_end: bool,
    start_cardinality: Option<TextRun>,
    end_cardinality: Option<TextRun>,
    out: &mut PrimitiveList,
) {
    let mut emit = Emitter::new(out, Layer::Edges, PrimitiveOwner::Edge(relationship));
    let stroke = Stroke {
        color,
        width,
        dashed: kind != EdgeKind::ForeignKey,
    };
    let n = polyline.len();
    let first = polyline.first().copied();
    let last = polyline.last().copied();
    let prev = if n >= 2 { Some(polyline[n - 2]) } else { None };
    if n > 0 {
        emit.push(Primitive::Polyline {
            points: polyline,
            stroke,
        });
    }
    if arrow_end && let (Some(tip), Some(from)) = (last, prev) {
        emit.push(Primitive::Arrow {
            tip,
            from,
            color,
            size: ARROW_SIZE,
        });
    }
    if let (Some(run), Some(start)) = (start_cardinality, first) {
        emit.push(Primitive::Text {
            origin: (start.0 + 4.0, start.1 - 4.0),
            run,
            color,
            align: TextAlign::Left,
            weight: TextWeight::Regular,
        });
    }
    if let (Some(run), Some(end)) = (end_cardinality, last) {
        emit.push(Primitive::Text {
            origin: (end.0 - 4.0, end.1 - 4.0),
            run,
            color,
            align: TextAlign::Right,
            weight: TextWeight::Regular,
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn emit_card_header(
    emit: &mut Emitter<'_>,
    kind: EntityKind,
    frame: Rect,
    header: Rect,
    title: TextRun,
    schema: Option<TextRun>,
    accent: Rgba8,
    fill: Rgba8,
    border: Rgba8,
    dragging: bool,
    locked: bool,
    has_comment: bool,
) {
    emit.push(Primitive::RoundedRect {
        rect: frame,
        radius: CARD_RADIUS,
        fill: Some(fill),
        stroke: Some(Stroke {
            color: border,
            width: 1.0,
            dashed: dragging,
        }),
    });
    emit.push(Primitive::PushClip {
        rect: frame,
        radius: CARD_RADIUS,
    });
    emit.push(Primitive::Rect {
        rect: header,
        fill: Some(accent),
        stroke: None,
    });
    let icon_y = header.y + (header.h - HEADER_ICON_SIZE).max(0.0) * 0.5;
    emit.push(Primitive::Icon {
        rect: Rect::new(header.x + 6.0, icon_y, HEADER_ICON_SIZE, HEADER_ICON_SIZE),
        icon: entity_kind_icon(kind),
        color: TEXT_COLOR,
    });
    let title_x = header.x + 6.0 + HEADER_ICON_SIZE + 4.0;
    let title_y = header.y + header.h * 0.5;
    emit.push(Primitive::Text {
        origin: (title_x, title_y),
        run: title,
        color: TEXT_COLOR,
        align: TextAlign::Left,
        weight: TextWeight::Bold,
    });
    if let Some(schema) = schema {
        emit.push(Primitive::Text {
            origin: (header.x + header.w - 6.0, title_y),
            run: schema,
            color: MUTED_TEXT_COLOR,
            align: TextAlign::Right,
            weight: TextWeight::Regular,
        });
    }
    let mut right_cursor = header.x + header.w - 6.0;
    if locked {
        right_cursor -= HEADER_ICON_SIZE;
        emit.push(Primitive::Icon {
            rect: Rect::new(right_cursor, icon_y, HEADER_ICON_SIZE, HEADER_ICON_SIZE),
            icon: IconKind::Lock,
            color: MUTED_TEXT_COLOR,
        });
        right_cursor -= 4.0;
    }
    if has_comment {
        right_cursor -= HEADER_ICON_SIZE;
        emit.push(Primitive::Icon {
            rect: Rect::new(right_cursor, icon_y, HEADER_ICON_SIZE, HEADER_ICON_SIZE),
            icon: IconKind::Comment,
            color: MUTED_TEXT_COLOR,
        });
    }
}

fn emit_card_row(
    emit: &mut Emitter<'_>,
    rect: Rect,
    name: TextRun,
    type_text: TextRun,
    badges: &[(Badge, Rect)],
    highlighted: bool,
    has_comment: bool,
) {
    if highlighted {
        emit.push(Primitive::Rect {
            rect,
            fill: Some(ROW_HIGHLIGHT_FILL),
            stroke: None,
        });
    }
    let row_mid_y = rect.y + rect.h * 0.5;
    let row_text_color = if highlighted {
        ACCENT_COLOR
    } else {
        TEXT_COLOR
    };
    let row_type_color = if highlighted {
        ACCENT_COLOR
    } else {
        MUTED_TEXT_COLOR
    };
    emit.push(Primitive::Text {
        origin: (rect.x + 6.0, row_mid_y),
        run: name,
        color: row_text_color,
        align: TextAlign::Left,
        weight: if highlighted {
            TextWeight::Bold
        } else {
            TextWeight::Regular
        },
    });
    for &(badge, badge_rect) in badges {
        emit.push(Primitive::Icon {
            rect: badge_rect,
            icon: badge_icon(badge),
            color: row_text_color,
        });
    }
    emit.push(Primitive::Text {
        origin: (rect.x + rect.w - 6.0, row_mid_y),
        run: type_text,
        color: row_type_color,
        align: TextAlign::Right,
        weight: TextWeight::Regular,
    });
    if has_comment {
        let size = (rect.h - 6.0).clamp(6.0, HEADER_ICON_SIZE);
        emit.push(Primitive::Icon {
            rect: Rect::new(
                rect.x + rect.w - size - 4.0,
                rect.y + (rect.h - size) * 0.5,
                size,
                size,
            ),
            icon: IconKind::Comment,
            color: MUTED_TEXT_COLOR,
        });
    }
}

fn emit_card_borrowed(card: &CardDraw, out: &mut PrimitiveList) {
    let mut emit = Emitter::new(out, Layer::Cards, PrimitiveOwner::Card(card.entity));
    emit_card_header(
        &mut emit,
        card.kind,
        card.frame,
        card.header,
        card.title.clone(),
        card.schema.clone(),
        card.accent,
        card.fill,
        card.border,
        card.dragging,
        card.locked,
        card.has_comment,
    );
    for row in &card.rows {
        emit_card_row(
            &mut emit,
            row.rect,
            row.name.clone(),
            row.type_text.clone(),
            &row.badges,
            row.highlighted,
            row.has_comment,
        );
    }
    emit.push(Primitive::PopClip);
}

fn emit_card_owned(card: CardDraw, out: &mut PrimitiveList) {
    let mut emit = Emitter::new(out, Layer::Cards, PrimitiveOwner::Card(card.entity));
    emit_card_header(
        &mut emit,
        card.kind,
        card.frame,
        card.header,
        card.title,
        card.schema,
        card.accent,
        card.fill,
        card.border,
        card.dragging,
        card.locked,
        card.has_comment,
    );
    for row in card.rows {
        let ColumnRowDraw {
            rect,
            name,
            type_text,
            badges,
            highlighted,
            has_comment,
        } = row;
        emit_card_row(
            &mut emit,
            rect,
            name,
            type_text,
            &badges,
            highlighted,
            has_comment,
        );
    }
    emit.push(Primitive::PopClip);
}

fn emit_port(port: &PortDraw, out: &mut PrimitiveList) {
    let mut emit = Emitter::new(
        out,
        Layer::Ports,
        PrimitiveOwner::Port(port.entity, port.column, port.side),
    );
    let r = PORT_HALF_SIZE;
    let rect = Rect::new(port.position.0 - r, port.position.1 - r, 2.0 * r, 2.0 * r);
    let fill = if port.highlighted || port.hovered {
        ACCENT_COLOR
    } else {
        HANDLE_FILL
    };
    emit.push(Primitive::RoundedRect {
        rect,
        radius: r,
        fill: Some(fill),
        stroke: Some(Stroke {
            color: ACCENT_COLOR,
            width: 1.0,
            dashed: false,
        }),
    });
}

fn emit_note(note: &NoteDraw, text: TextRun, out: &mut PrimitiveList) {
    emit_note_parts(
        note.note,
        note.rect,
        note.fill,
        note.border,
        text,
        note.selected,
        note.dragging,
        out,
    );
}

#[allow(clippy::too_many_arguments)]
fn emit_note_parts(
    note_id: NoteId,
    rect: Rect,
    fill: Rgba8,
    border: Rgba8,
    text: TextRun,
    selected: bool,
    dragging: bool,
    out: &mut PrimitiveList,
) {
    let mut emit = Emitter::new(out, Layer::Notes, PrimitiveOwner::Note(note_id));
    emit.push(Primitive::RoundedRect {
        rect,
        radius: NOTE_RADIUS,
        fill: Some(fill),
        stroke: Some(Stroke {
            color: border,
            width: if selected { 2.0 } else { 1.0 },
            dashed: dragging,
        }),
    });
    emit.push(Primitive::PushClip {
        rect,
        radius: NOTE_RADIUS,
    });
    emit.push(Primitive::Text {
        origin: (rect.x + 6.0, rect.y + 6.0),
        run: text,
        color: TEXT_COLOR,
        align: TextAlign::Left,
        weight: TextWeight::Regular,
    });
    emit.push(Primitive::PopClip);
}

fn emit_overlay_borrowed(index: usize, overlay: &OverlayDraw, out: &mut PrimitiveList) {
    let mut emit = Emitter::new(out, Layer::Overlays, PrimitiveOwner::Overlay(index));
    match overlay {
        OverlayDraw::ConnectPreview { polyline, color } => {
            emit_connect_preview(&mut emit, polyline.clone(), *color);
        }
        OverlayDraw::RemoteDrag { rect, color, label } => {
            emit_remote_drag(&mut emit, *rect, *color, label.clone());
        }
        other => emit_overlay_copy(&mut emit, other),
    }
}

fn emit_overlay_owned(index: usize, overlay: OverlayDraw, out: &mut PrimitiveList) {
    let mut emit = Emitter::new(out, Layer::Overlays, PrimitiveOwner::Overlay(index));
    match overlay {
        OverlayDraw::ConnectPreview { polyline, color } => {
            emit_connect_preview(&mut emit, polyline, color);
        }
        OverlayDraw::RemoteDrag { rect, color, label } => {
            emit_remote_drag(&mut emit, rect, color, label);
        }
        ref other => emit_overlay_copy(&mut emit, other),
    }
}

fn emit_connect_preview(emit: &mut Emitter<'_>, polyline: Vec<(f64, f64)>, color: Rgba8) {
    let n = polyline.len();
    let tip = if n >= 2 { Some(polyline[n - 1]) } else { None };
    let from = if n >= 2 { Some(polyline[n - 2]) } else { None };
    if n > 0 {
        emit.push(Primitive::Polyline {
            points: polyline,
            stroke: Stroke {
                color,
                width: 1.5,
                dashed: true,
            },
        });
    }
    if let (Some(tip), Some(from)) = (tip, from) {
        emit.push(Primitive::Arrow {
            tip,
            from,
            color,
            size: ARROW_SIZE,
        });
    }
}

fn emit_remote_drag(emit: &mut Emitter<'_>, rect: Rect, color: Rgba8, label: TextRun) {
    emit.push(Primitive::RoundedRect {
        rect,
        radius: CARD_RADIUS,
        fill: None,
        stroke: Some(Stroke {
            color,
            width: 1.5,
            dashed: true,
        }),
    });
    emit.push(Primitive::Text {
        origin: (rect.x + 4.0, rect.y - 4.0),
        run: label,
        color,
        align: TextAlign::Left,
        weight: TextWeight::Bold,
    });
}

fn emit_overlay_copy(emit: &mut Emitter<'_>, overlay: &OverlayDraw) {
    match overlay {
        OverlayDraw::SelectionOutline { rect } => {
            emit.push(Primitive::RoundedRect {
                rect: *rect,
                radius: CARD_RADIUS,
                fill: None,
                stroke: Some(Stroke {
                    color: ACCENT_COLOR,
                    width: 2.0,
                    dashed: false,
                }),
            });
        }
        OverlayDraw::HoverOutline { rect } => {
            emit.push(Primitive::RoundedRect {
                rect: *rect,
                radius: CARD_RADIUS,
                fill: None,
                stroke: Some(Stroke {
                    color: HOVER_COLOR,
                    width: 1.5,
                    dashed: false,
                }),
            });
        }
        OverlayDraw::Marquee { rect } => {
            emit.push(Primitive::Rect {
                rect: *rect,
                fill: Some(MARQUEE_FILL),
                stroke: Some(Stroke {
                    color: ACCENT_COLOR,
                    width: 1.0,
                    dashed: true,
                }),
            });
        }
        OverlayDraw::ConnectTarget { rect } => {
            emit.push(Primitive::RoundedRect {
                rect: *rect,
                radius: CARD_RADIUS,
                fill: None,
                stroke: Some(Stroke {
                    color: ACCENT_COLOR,
                    width: 2.0,
                    dashed: false,
                }),
            });
        }
        OverlayDraw::DragOutline { rect } => {
            emit.push(Primitive::RoundedRect {
                rect: *rect,
                radius: CARD_RADIUS,
                fill: None,
                stroke: Some(Stroke {
                    color: ACCENT_COLOR,
                    width: 1.5,
                    dashed: true,
                }),
            });
        }
        OverlayDraw::Handle { rect, .. } => {
            emit.push(Primitive::RoundedRect {
                rect: *rect,
                radius: HANDLE_RADIUS,
                fill: Some(HANDLE_FILL),
                stroke: Some(Stroke {
                    color: ACCENT_COLOR,
                    width: 1.5,
                    dashed: false,
                }),
            });
        }
        OverlayDraw::SnapGuide { from, to } => {
            emit.push(Primitive::Polyline {
                points: vec![*from, *to],
                stroke: Stroke {
                    color: ACCENT_COLOR,
                    width: 1.0,
                    dashed: true,
                },
            });
        }
        OverlayDraw::RemoteSelection { rect, color } => {
            emit.push(Primitive::RoundedRect {
                rect: *rect,
                radius: CARD_RADIUS,
                fill: None,
                stroke: Some(Stroke {
                    color: *color,
                    width: 2.0,
                    dashed: false,
                }),
            });
        }
        OverlayDraw::ConnectPreview { .. } | OverlayDraw::RemoteDrag { .. } => {}
    }
}

fn emit_cursor(index: usize, cursor: &CursorDraw, label: TextRun, out: &mut PrimitiveList) {
    emit_cursor_parts(index, cursor.position, cursor.color, label, out);
}

fn emit_cursor_parts(
    index: usize,
    position: (f64, f64),
    color: Rgba8,
    label: TextRun,
    out: &mut PrimitiveList,
) {
    let mut emit = Emitter::new(out, Layer::Cursors, PrimitiveOwner::Cursor(index));
    let (x, y) = position;
    emit.push(Primitive::Icon {
        rect: Rect::new(x, y, CURSOR_ICON_SIZE, CURSOR_ICON_SIZE),
        icon: IconKind::Cursor,
        color,
    });
    let pill_w = (label.max_width).min(120.0);
    let pill_h = (label.font_size + 6.0).max(16.0);
    emit.push(Primitive::RoundedRect {
        rect: Rect::new(x + 12.0, y + 12.0, pill_w, pill_h),
        radius: 3.0,
        fill: Some(color),
        stroke: None,
    });
    emit.push(Primitive::Text {
        origin: (x + 16.0, y + 12.0 + pill_h * 0.5),
        run: label,
        color: HANDLE_FILL,
        align: TextAlign::Left,
        weight: TextWeight::Bold,
    });
}

fn entity_kind_icon(kind: EntityKind) -> IconKind {
    match kind {
        EntityKind::Table => IconKind::Table,
        EntityKind::View => IconKind::View,
        EntityKind::MaterializedView => IconKind::MaterializedView,
        EntityKind::ExternalPlaceholder => IconKind::ExternalPlaceholder,
    }
}

fn badge_icon(badge: Badge) -> IconKind {
    match badge {
        Badge::PrimaryKey => IconKind::BadgePrimaryKey,
        Badge::ForeignKey => IconKind::BadgeForeignKey,
        Badge::Unique => IconKind::BadgeUnique,
        Badge::Nullable => IconKind::BadgeNullable,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use sqlly_diagram_geometry::{Camera, Point, Rect as WorldRect};
    use sqlly_diagram_model::{EntityId, Rgba8, ViewFilters};

    use super::*;
    use crate::arrange::{ResizeHandle, SnapGuide};
    use crate::controller::{HandleId, ResizeTarget};
    use crate::scene::{
        DragPreview, RemoteCursor, RemoteDrag, RemoteSelection, SceneCache, SceneOptions,
        SceneView, build_scene_with_options,
    };
    use crate::testfix::{Fixture, fx, viewport};
    use crate::visibility::VisibilityOptions;

    #[test]
    fn build_primitives_is_deterministic_and_z_ordered() {
        let (f, diagram) = Fixture::build();
        let camera = Camera::default();
        let mut cache = SceneCache::new();
        let drag_positions: BTreeMap<EntityId, Point> = BTreeMap::new();
        let filters = ViewFilters::default();
        let selection = vec![f.users];
        let handles = vec![HandleId::Resize {
            target: ResizeTarget::Entity(f.users),
            handle: ResizeHandle::SouthEast,
        }];
        let guides = vec![SnapGuide {
            from: Point::new(fx(40.0), fx(0.0)),
            to: Point::new(fx(40.0), fx(200.0)),
        }];
        let remote_sel = vec![RemoteSelection {
            color: Rgba8::new(16, 185, 129, 255),
            entities: vec![f.orders],
        }];
        let remote_drag = vec![RemoteDrag {
            color: Rgba8::new(245, 158, 11, 255),
            label: "sam".into(),
            entity: f.orders,
            position: Point::new(fx(400.0), fx(80.0)),
        }];
        let visibility = VisibilityOptions::default();
        let preview = DragPreview::default();

        cache.set_handles(&handles);
        let list = build_scene_with_options(
            &diagram,
            &camera,
            viewport(),
            SceneView {
                selection: &selection,
                selected_relationships: &[],
                hover: None,
                drag_positions: &drag_positions,
                marquee: Some(WorldRect::from_corners(
                    Point::new(fx(10.0), fx(10.0)),
                    Point::new(fx(120.0), fx(90.0)),
                )),
                connect: None,
                connect_target: None,
                cursors: vec![RemoteCursor {
                    position: Point::new(fx(200.0), fx(150.0)),
                    color: Rgba8::new(239, 68, 68, 255),
                    label: "ana".into(),
                }],
                filters: &filters,
            },
            &SceneOptions {
                visibility: &visibility,
                selected_areas: &[],
                selected_notes: &[],
                preview: &preview,
                handles: &handles,
                snap_guides: &guides,
                remote_selections: &remote_sel,
                remote_drags: &remote_drag,
            },
            &mut cache,
        );

        let a = list.primitives();
        let b = build_primitives(&list);
        assert_eq!(a, b, "primitive lowering must be deterministic");
        assert_eq!(
            a,
            list.clone().into_primitives(),
            "owned primitive lowering must match borrowed lowering"
        );
        assert!(!a.is_empty());

        // Z-order is monotonically non-decreasing across the entire stream.
        for pair in a.items.windows(2) {
            assert!(
                pair[0].z <= pair[1].z,
                "z decreased from {:?} ({}) to {:?} ({})",
                pair[0].id,
                pair[0].z,
                pair[1].id,
                pair[1].z
            );
        }

        // Every PrimitiveId is unique within the frame.
        let ids: BTreeSet<PrimitiveId> = a.items.iter().map(|item| item.id).collect();
        assert_eq!(ids.len(), a.items.len(), "primitive IDs must be unique");

        // Clips are strictly balanced and never negative.
        let mut depth: i32 = 0;
        for item in &a.items {
            match item.primitive {
                Primitive::PushClip { .. } => depth += 1,
                Primitive::PopClip => {
                    depth -= 1;
                    assert!(depth >= 0, "PopClip without matching PushClip");
                }
                _ => {}
            }
        }
        assert_eq!(depth, 0, "unclosed PushClip in primitive stream");

        // Notes strictly draw above cards.
        let max_card_z = a
            .items
            .iter()
            .filter(|i| i.id.layer == Layer::Cards)
            .map(|i| i.z)
            .max()
            .expect("cards present");
        let min_note_z = a
            .items
            .iter()
            .filter(|i| i.id.layer == Layer::Notes)
            .map(|i| i.z)
            .min()
            .expect("notes present");
        assert!(max_card_z < min_note_z, "notes must paint above cards");

        // Every Spec §9 primitive variant is exercised.
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::Rect { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::RoundedRect { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::Text { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::Polyline { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::Arrow { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::Icon { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::PushClip { .. }))
        );
        assert!(
            a.items
                .iter()
                .any(|i| matches!(i.primitive, Primitive::PopClip))
        );
    }

    #[test]
    fn edge_kind_maps_solid_fk_and_dashed_dependency() {
        let (_f, mut diagram) = Fixture::build();
        let camera = Camera::default();
        let mut cache = SceneCache::new();
        let drag: BTreeMap<EntityId, Point> = BTreeMap::new();
        let filters = ViewFilters::default();
        let make_view = || SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: &drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };

        let fk_prims =
            crate::scene::build_scene(&diagram, &camera, viewport(), make_view(), &mut cache)
                .primitives();
        let fk_stroke = fk_prims
            .items
            .iter()
            .find_map(|i| match (&i.id.owner, &i.primitive) {
                (PrimitiveOwner::Edge(_), Primitive::Polyline { stroke, .. }) => Some(*stroke),
                _ => None,
            })
            .expect("fk polyline");
        assert!(!fk_stroke.dashed, "enforced FK must be solid");

        for rel in diagram.relationships.values_mut() {
            rel.kind = sqlly_diagram_model::RelationshipKind::Dependency;
        }
        let dep_prims =
            crate::scene::build_scene(&diagram, &camera, viewport(), make_view(), &mut cache)
                .primitives();
        let dep_stroke = dep_prims
            .items
            .iter()
            .find_map(|i| match (&i.id.owner, &i.primitive) {
                (PrimitiveOwner::Edge(_), Primitive::Polyline { stroke, .. }) => Some(*stroke),
                _ => None,
            })
            .expect("dependency polyline");
        assert!(dep_stroke.dashed, "dependency edge must be dashed");
    }
}
