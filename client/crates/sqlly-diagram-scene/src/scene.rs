//! [`build_scene`]: the per-frame draw list, plus [`SceneCache`], the geometry
//! caches shared with the interaction controller.
//!
//! # Pipeline
//!
//! 1. [`SceneCache::sync_scene`] resolves visibility through
//!    [`effective_visibility`] and hashes the content the caches depend on:
//!    real text, column order, column pairs, waypoint coordinates, rects.
//!    A matching fingerprint rebuilds nothing (Spec §9: "invalidate only
//!    affected geometry; no per-frame rebuild").
//! 2. When only drag previews moved, the index is patched: the cards whose
//!    rect changed are re-placed and only the relationships near them, or
//!    touching them, are rerouted. The R-tree is never cleared.
//! 3. When the document changed, every region is diffed against what is
//!    already indexed, so only regions whose bounds or stacking changed are
//!    removed and re-inserted.
//! 4. The visible world rect is computed from the camera and only the
//!    intersecting owners are drawn (viewport culling), each layer in
//!    deterministic order: `BTreeMap` iteration and the layout's documented
//!    `z_order` semantics — no `HashMap`, no sort by floating-point keys.
//!
//! During drags the route cache serves reroutes with a cheaper A* budget under
//! a separate key, so the committed frame always reroutes at full quality
//! without anyone having to remember to invalidate anything.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::hash::Hash;
use std::sync::Arc;

use sqlly_diagram_geometry::route::{self, Port, RouteOptions, Side};
use sqlly_diagram_geometry::spatial::{RegionHandle, RegionKind, SpatialIndex};
use sqlly_diagram_geometry::{Camera, Fixed, Point, Rect, Size, UNITS_PER_PIXEL};
use sqlly_diagram_model::{
    AreaId, Column, ColumnId, ConstraintKind, Diagram, DiagramId, DisplayMode, Entity, EntityId,
    NoteId, Relationship, RelationshipId, RelationshipKind, Rgba8, SchemaId, ViewFilters,
};

use crate::arrange::resize_anchor;
use crate::controller::{HandleId, HitOwner, PortAnchor, ResizeTarget};
use crate::draw::{
    AreaDraw, BackgroundDraw, Badge, CardDraw, ColumnRowDraw, CursorDraw, DrawList, EdgeDraw,
    EdgeKind, GridDraw, NoteDraw, OverlayDraw, PortDraw, Rect as ScreenRect, TextRun,
};
use crate::hash::{FastMap, FastSet, Hasher};
use crate::lod::{
    BADGES_MIN_ZOOM, CARD_ROWS_MIN_ZOOM, EDGE_LABELS_MIN_ZOOM, GRID_MIN_ZOOM, PORTS_MIN_ZOOM,
};
use crate::text::{FALLBACK_MEASURER, TextMeasurer};
use crate::visibility::{Visibility, VisibilityOptions, effective_visibility};

/// Card header strip height, logical px.
pub const HEADER_HEIGHT: f64 = 28.0;
/// Column row height, logical px.
pub const ROW_HEIGHT: f64 = 20.0;
/// Card width when a card has no content to measure (an entity with no name),
/// logical px. Cards with content are sized from [`measured_card_size`].
pub const DEFAULT_CARD_WIDTH: f64 = 180.0;
/// Narrowest a content-sized card gets, logical px.
pub const MIN_CARD_WIDTH: f64 = 96.0;
/// Widest a content-sized card gets before the renderer truncates, logical px.
pub const MAX_CARD_WIDTH: f64 = 480.0;
/// Inner padding between a card frame and its content, logical px.
pub const CARD_PADDING: f64 = 6.0;
/// Half-width of a port hit/draw region, logical px.
pub const PORT_HALF_WIDTH: f64 = 4.0;
/// Half-thickness of an edge's hit region, logical px.
pub const EDGE_HIT_HALF: f64 = 4.0;
/// Spacing between parallel edges between the same entity pair, logical px.
pub const PARALLEL_EDGE_SPACING: f64 = 12.0;
/// Culling margin around the viewport, logical px (at current zoom).
pub const CULL_MARGIN: f64 = 64.0;
/// World-space distance a moving card can be from an edge and still change
/// its route (the router's corridor slack plus its clearance).
pub const ROUTE_INFLUENCE: f64 = 64.0;
/// Grid spacing in world px before zoom coarsening doubles it.
pub const GRID_BASE_SPACING: f64 = 20.0;
/// Narrowest the grid gets in viewport px before it coarsens.
pub const GRID_MIN_SCREEN_SPACING: f64 = 8.0;
/// Side length of an interaction handle's hit region, world px.
pub const HANDLE_SIZE: f64 = 8.0;
/// Title font size, logical px.
pub const TITLE_FONT_SIZE: f64 = 13.0;
/// Schema badge font size, logical px.
pub const SCHEMA_FONT_SIZE: f64 = 10.0;
/// Column name font size, logical px.
pub const NAME_FONT_SIZE: f64 = 12.0;
/// Column type font size, logical px.
pub const TYPE_FONT_SIZE: f64 = 11.0;
/// Space one badge glyph reserves in a row (glyph plus gap), logical px.
pub const BADGE_SLOT: f64 = 10.0;
/// Gap after the last badge, logical px.
pub const BADGE_TAIL: f64 = 2.0;
/// Gap between a column name and its type, logical px.
pub const NAME_TYPE_GAP: f64 = 16.0;
/// Space a comment indicator reserves, logical px.
pub const COMMENT_SLOT: f64 = 16.0;
/// Default card fill (neutral; renderers substitute their theme surface).
pub const CARD_FILL: Rgba8 = Rgba8 {
    r: 255,
    g: 255,
    b: 255,
    a: 255,
};
/// Default card border (neutral; renderers substitute their theme border).
pub const CARD_BORDER: Rgba8 = Rgba8 {
    r: 128,
    g: 128,
    b: 128,
    a: 255,
};
/// Default edge stroke (neutral; renderers substitute their theme).
pub const EDGE_COLOR: Rgba8 = Rgba8::NEUTRAL;

/// Stacking base for areas: a nested child sits one above its parent.
const AREA_Z: i32 = 0;
/// Stacking base for entity cards: `AREA_Z + MAX_AREA_DEPTH` is reserved below.
const ENTITY_Z: i32 = 1_000;
/// Stacking base for notes, so any note beats any card.
const NOTE_Z: i32 = 1_000_000;
/// Stacking value for interaction handles, above every port.
const HANDLE_Z: i32 = i32::MAX;
/// Deepest area nesting the stacking order can tell apart.
const MAX_AREA_DEPTH: i32 = AREA_Z + ENTITY_Z - 1;

/// Precomputed fixed-point layout constants (avoids repeated `Fixed::from_f64`
/// conversions inside hot loops).
const PX_HEADER_HEIGHT: Fixed = Fixed::from_raw((HEADER_HEIGHT as i64) * UNITS_PER_PIXEL);
const PX_HEADER_HALF: Fixed = Fixed::from_raw((HEADER_HEIGHT as i64) * UNITS_PER_PIXEL / 2);
const PX_ROW_HALF: Fixed = Fixed::from_raw((ROW_HEIGHT as i64) * UNITS_PER_PIXEL / 2);
const PX_DEFAULT_CARD_WIDTH: Fixed = Fixed::from_raw((DEFAULT_CARD_WIDTH as i64) * UNITS_PER_PIXEL);
const PX_PORT_HALF_WIDTH: Fixed = Fixed::from_raw((PORT_HALF_WIDTH as i64) * UNITS_PER_PIXEL);
const PX_CARD_ANCHOR_HALF_WIDTH: Fixed =
    Fixed::from_raw((CARD_ANCHOR_HALF_WIDTH as i64) * UNITS_PER_PIXEL);
const PX_EDGE_HIT_HALF: Fixed = Fixed::from_raw((EDGE_HIT_HALF as i64) * UNITS_PER_PIXEL);
const PX_PARALLEL_EDGE_SPACING: Fixed =
    Fixed::from_raw((PARALLEL_EDGE_SPACING as i64) * UNITS_PER_PIXEL);
const PX_ROUTE_INFLUENCE: Fixed = Fixed::from_raw((ROUTE_INFLUENCE as i64) * UNITS_PER_PIXEL);
const PX_HANDLE_HALF: Fixed = Fixed::from_raw((HANDLE_SIZE as i64) * UNITS_PER_PIXEL / 2);
const ROW_BASE_OFFSET_RAW: i64 =
    ((HEADER_HEIGHT as i64) + (CARD_PADDING as i64) + (ROW_HEIGHT as i64) / 2) * UNITS_PER_PIXEL;
const ROW_STEP_RAW: i64 = (ROW_HEIGHT as i64) * UNITS_PER_PIXEL;

/// Zero-allocation 4-bit column badge mask bits.
const BADGE_PK: u8 = 1 << 0;
const BADGE_FK: u8 = 1 << 1;
const BADGE_UNIQUE: u8 = 1 << 2;
const BADGE_NULLABLE: u8 = 1 << 3;

/// Small-slice / hash-set lookup for per-frame selection slices (zero heap
/// allocation when `len <= 8`).
enum SelectionLookup<'a, T> {
    Empty,
    Slice(&'a [T]),
    Set(FastSet<T>),
}

impl<'a, T: Copy + Eq + Hash> SelectionLookup<'a, T> {
    #[inline]
    fn from_slice(slice: &'a [T]) -> Self {
        if slice.is_empty() {
            SelectionLookup::Empty
        } else if slice.len() <= 8 {
            SelectionLookup::Slice(slice)
        } else {
            SelectionLookup::Set(slice.iter().copied().collect())
        }
    }

    #[inline]
    fn is_empty(&self) -> bool {
        matches!(self, SelectionLookup::Empty)
    }

    #[inline]
    fn contains(&self, value: &T) -> bool {
        match self {
            SelectionLookup::Empty => false,
            SelectionLookup::Slice(slice) => slice.contains(value),
            SelectionLookup::Set(set) => set.contains(value),
        }
    }
}

/// Per-frame view state the host layers over the canonical document. All of
/// it is local (Spec §1: selection and camera live in `PersonalView`, drags
/// are previews).
pub struct SceneView<'a> {
    /// Selected entities, in selection order.
    pub selection: &'a [EntityId],
    /// Selected relationships.
    pub selected_relationships: &'a [RelationshipId],
    /// The object under the pointer, if any.
    pub hover: Option<HitOwner>,
    /// Move-drag previews in world space (entities absent from the map draw
    /// at their layout position).
    pub drag_positions: &'a BTreeMap<EntityId, Point>,
    /// Active marquee rect in world space.
    pub marquee: Option<Rect>,
    /// In-flight connection: source port and the current world point.
    pub connect: Option<(PortAnchor, Point)>,
    /// Entity whose ports are highlighted as the connect drop target.
    pub connect_target: Option<EntityId>,
    /// Remote collaborator cursors (presence-derived by the host).
    pub cursors: Vec<RemoteCursor>,
    /// Personal filters (hidden objects are neither drawn nor hit).
    pub filters: &'a ViewFilters,
}

/// One remote collaborator's cursor sample, already reduced from presence.
#[derive(Clone, Debug)]
pub struct RemoteCursor {
    /// World position.
    pub position: Point,
    /// The session's stable presence color.
    pub color: Rgba8,
    /// Bounded display name.
    pub label: String,
}

/// A remote collaborator's selection, reduced from presence: outlined in
/// their color without touching the local selection.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteSelection {
    /// The collaborator's presence color.
    pub color: Rgba8,
    /// The entities they have selected.
    pub entities: Vec<EntityId>,
}

/// A remote collaborator's in-flight drag: the ghost of one card at the
/// position they are dragging it to (Spec §7: "Publish drag preview entity
/// ID/position separately from durable move").
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteDrag {
    /// The collaborator's presence color.
    pub color: Rgba8,
    /// Bounded display name.
    pub label: String,
    /// The entity being dragged.
    pub entity: EntityId,
    /// Where the card's top-left currently sits, in world space.
    pub position: Point,
}

/// In-flight, uncommitted geometry layered over the layout for one frame.
/// Drags write here so the canvas previews without mutating the document;
/// everything is dropped when the drag commits or cancels.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DragPreview {
    /// Entity positions (move drags, area group moves).
    pub positions: BTreeMap<EntityId, Point>,
    /// Card sizes (card resize).
    pub sizes: BTreeMap<EntityId, Size>,
    /// Note rects (note move and resize).
    pub notes: BTreeMap<NoteId, Rect>,
    /// Area rects (area resize and group move).
    pub areas: BTreeMap<AreaId, Rect>,
    /// Manual edge waypoints (waypoint editing), per relationship.
    pub waypoints: BTreeMap<RelationshipId, Vec<Point>>,
}

impl DragPreview {
    /// True when nothing is being previewed.
    pub fn is_empty(&self) -> bool {
        self.positions.is_empty()
            && self.sizes.is_empty()
            && self.notes.is_empty()
            && self.areas.is_empty()
            && self.waypoints.is_empty()
    }

    /// A preview of entity positions only.
    pub fn from_positions(positions: &BTreeMap<EntityId, Point>) -> Self {
        DragPreview {
            positions: positions.clone(),
            ..DragPreview::default()
        }
    }

    fn hash_into(&self, hash: &mut Hasher) {
        for (id, point) in &self.positions {
            hash.write_id(&id.as_uuid());
            hash.write_point(*point);
        }
        for (id, size) in &self.sizes {
            hash.write_id(&id.as_uuid());
            hash.write_fixed(size.w);
            hash.write_fixed(size.h);
        }
        for (id, rect) in &self.notes {
            hash.write_id(&id.as_uuid());
            hash.write_rect(*rect);
        }
        for (id, rect) in &self.areas {
            hash.write_id(&id.as_uuid());
            hash.write_rect(*rect);
        }
        for (id, points) in &self.waypoints {
            hash.write_id(&id.as_uuid());
            hash.write_usize(points.len());
            for point in points {
                hash.write_point(*point);
            }
        }
    }
}

static EMPTY_VISIBILITY: VisibilityOptions = VisibilityOptions {
    kinds: BTreeSet::new(),
    neighborhood: None,
    locked: BTreeSet::new(),
};
static EMPTY_PREVIEW: DragPreview = DragPreview {
    positions: BTreeMap::new(),
    sizes: BTreeMap::new(),
    notes: BTreeMap::new(),
    areas: BTreeMap::new(),
    waypoints: BTreeMap::new(),
};

/// Everything [`build_scene_with_options`] needs beyond the legacy
/// [`SceneView`]. All fields default to "nothing extra", so
/// `&SceneOptions::default()` behaves exactly like [`build_scene`].
pub struct SceneOptions<'a> {
    /// Entity-kind filter, neighborhood focus and the locked-entity set.
    pub visibility: &'a VisibilityOptions,
    /// Selected areas.
    pub selected_areas: &'a [AreaId],
    /// Selected notes.
    pub selected_notes: &'a [NoteId],
    /// In-flight geometry beyond entity positions (those still travel in
    /// [`SceneView::drag_positions`], which wins on a conflict).
    pub preview: &'a DragPreview,
    /// Interaction handles to draw and hit-test (the controller computes
    /// these from its selection).
    pub handles: &'a [HandleId],
    /// Snapping guides to draw under the dragged object.
    pub snap_guides: &'a [crate::arrange::SnapGuide],
    /// Remote collaborators' selection outlines.
    pub remote_selections: &'a [RemoteSelection],
    /// Remote collaborators' drag ghosts.
    pub remote_drags: &'a [RemoteDrag],
}

impl Default for SceneOptions<'_> {
    fn default() -> Self {
        SceneOptions {
            visibility: &EMPTY_VISIBILITY,
            selected_areas: &[],
            selected_notes: &[],
            preview: &EMPTY_PREVIEW,
            handles: &[],
            snap_guides: &[],
            remote_selections: &[],
            remote_drags: &[],
        }
    }
}

/// What a hit test found, with the detail the owner type cannot carry.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HitInfo {
    /// The diagram object.
    pub owner: HitOwner,
    /// The region role that matched (port, card or edge segment).
    pub kind: RegionKind,
    /// For column ports and collapsed-card anchors: the card side the region
    /// sits on. `None` for every other owner.
    pub side: Option<Side>,
}

/// Counters describing how much work the cache did. Hosts show them in
/// diagnostics; tests assert that drag frames patch rather than rebuild.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SceneCacheStats {
    /// Regions currently indexed.
    pub regions: usize,
    /// Total regions ever inserted.
    pub index_inserts: u64,
    /// Total regions ever removed.
    pub index_removes: u64,
    /// Syncs that re-derived the whole document.
    pub full_rebuilds: u64,
    /// Syncs that only patched drag previews.
    pub incremental_syncs: u64,
    /// Routes computed by the router.
    pub routes_computed: u64,
    /// Routes served from the route cache.
    pub route_cache_hits: u64,
}

/// Converts a model point to a geometry point (1:1 raw units).
pub fn geom_point(p: sqlly_diagram_model::Point) -> Point {
    Point::new(Fixed::from_raw(p.x.0), Fixed::from_raw(p.y.0))
}

/// Converts a model size to a geometry size (1:1 raw units).
pub fn geom_size(s: sqlly_diagram_model::Size) -> Size {
    Size::new(Fixed::from_raw(s.w.0), Fixed::from_raw(s.h.0))
}

/// Converts a model rect to a geometry rect (1:1 raw units).
pub fn geom_rect(r: sqlly_diagram_model::Rect) -> Rect {
    Rect::new(geom_point(r.origin), geom_size(r.size))
}

/// Converts a geometry point to a model point (1:1 raw units).
pub fn model_point(p: Point) -> sqlly_diagram_model::Point {
    sqlly_diagram_model::Point {
        x: sqlly_diagram_model::LogicalPx(p.x.raw()),
        y: sqlly_diagram_model::LogicalPx(p.y.raw()),
    }
}

/// Converts a geometry size to a model size (1:1 raw units).
pub fn model_size(s: Size) -> sqlly_diagram_model::Size {
    sqlly_diagram_model::Size {
        w: sqlly_diagram_model::LogicalPx(s.w.raw()),
        h: sqlly_diagram_model::LogicalPx(s.h.raw()),
    }
}

/// Converts a geometry rect to a model rect (1:1 raw units).
pub fn model_rect(r: Rect) -> sqlly_diagram_model::Rect {
    sqlly_diagram_model::Rect {
        origin: model_point(r.origin),
        size: model_size(r.size),
    }
}

/// The paint and pick order of the entities: the layout's `z_order` back to
/// front, then every unlisted entity in map order. Missing and duplicate
/// entries are ignored, so each entity appears exactly once.
pub fn draw_order(diagram: &Diagram) -> Vec<EntityId> {
    if diagram.layout.z_order.is_empty() {
        return diagram.entities.keys().copied().collect();
    }
    let mut order = Vec::with_capacity(diagram.entities.len());
    let mut seen: FastSet<EntityId> =
        FastSet::with_capacity_and_hasher(diagram.entities.len(), Default::default());
    for id in &diagram.layout.z_order {
        if diagram.entities.contains_key(id) && seen.insert(*id) {
            order.push(*id);
        }
    }
    for id in diagram.entities.keys() {
        if seen.insert(*id) {
            order.push(*id);
        }
    }
    order
}

/// True when the entity's display mode is compact (header only).
pub fn is_collapsed(diagram: &Diagram, entity: EntityId) -> bool {
    !diagram.layout.display_modes.is_empty()
        && diagram.layout.display_modes.get(&entity) == Some(&DisplayMode::Compact)
}

/// The deterministic card size for an entity: the layout override when there
/// is one, else the content measured with the fallback measurer. This is the
/// standalone form; a cache with a host measurer resolves the same question
/// through [`SceneCache::card_size`].
pub fn default_card_size(diagram: &Diagram, entity: &Entity) -> Size {
    match diagram.layout.sizes.get(&entity.id) {
        Some(size) => sanitize_size(geom_size(*size)),
        None => measured_card_size(entity, diagram, &FALLBACK_MEASURER),
    }
}

/// The expanded size of a card from its content: the widest of the header and
/// every row (badges, name, gap, type), clamped to
/// `MIN_CARD_WIDTH..=MAX_CARD_WIDTH`, and a height of one row per column.
pub fn measured_card_size(entity: &Entity, diagram: &Diagram, measurer: &dyn TextMeasurer) -> Size {
    let mut fk_cols: Vec<ColumnId> = Vec::new();
    for rel in diagram.relationships.values() {
        if rel.source_entity == entity.id {
            for &(source_col, _) in &rel.column_pairs {
                fk_cols.push(source_col);
            }
        }
    }
    measured_card_size_with_fk(entity, diagram, measurer, &fk_cols)
}

fn measured_card_size_with_fk(
    entity: &Entity,
    diagram: &Diagram,
    measurer: &dyn TextMeasurer,
    fk_cols: &[ColumnId],
) -> Size {
    let mut width =
        CARD_PADDING + measurer.measure(&entity.name, TITLE_FONT_SIZE) * 1.12 + CARD_PADDING;
    if let Some(schema) = diagram.schemas.get(&entity.schema) {
        width += NAME_TYPE_GAP + measurer.measure(&schema.name, SCHEMA_FONT_SIZE) * 1.12;
    }
    if entity_has_comment(entity) {
        width += COMMENT_SLOT;
    }
    let badge_masks = EntityBadgeMasks::compute(entity, fk_cols);
    let mut data_iter = entity.column_data.iter();
    let mut in_order = true;
    for (idx, column_id) in entity.columns.iter().enumerate() {
        let column = if in_order {
            match data_iter.next() {
                Some((k, v)) if k == column_id => Some(v),
                _ => {
                    in_order = false;
                    entity.column_data.get(column_id)
                }
            }
        } else {
            entity.column_data.get(column_id)
        };
        let Some(column) = column else {
            continue;
        };
        let mask = badge_masks.get(idx, column.nullable);
        let badges = mask.count_ones() as usize;
        let badge_room = if badges == 0 {
            0.0
        } else {
            badges as f64 * BADGE_SLOT + BADGE_TAIL
        };
        let comment = u8::from(column_has_comment(column)) as f64 * COMMENT_SLOT;
        let row = CARD_PADDING
            + badge_room
            + measurer.measure(&column.name, NAME_FONT_SIZE) * 1.12
            + NAME_TYPE_GAP
            + measurer.measure(&column.normalized_type, TYPE_FONT_SIZE) * 1.12
            + CARD_PADDING
            + comment;
        width = width.max(row);
    }
    let height = HEADER_HEIGHT + 2.0 * CARD_PADDING + entity.columns.len() as f64 * ROW_HEIGHT;
    Size::new(px(width.clamp(MIN_CARD_WIDTH, MAX_CARD_WIDTH)), px(height))
}

/// The world rect of an entity card this frame: layout position (or drag
/// preview) times the layout size (or the deterministic default), cut down to
/// the header when the card is collapsed.
pub fn card_rect(
    diagram: &Diagram,
    entity_id: EntityId,
    drag: &BTreeMap<EntityId, Point>,
) -> Option<Rect> {
    let entity = diagram.entities.get(&entity_id)?;
    let mut size = default_card_size(diagram, entity);
    if is_collapsed(diagram, entity_id) {
        size = Size::new(size.w, PX_HEADER_HEIGHT);
    }
    let position = drag
        .get(&entity_id)
        .copied()
        .or_else(|| {
            diagram
                .layout
                .positions
                .get(&entity_id)
                .copied()
                .map(geom_point)
        })
        .unwrap_or_default();
    Some(Rect::new(position, size))
}

/// The world rect the camera shows through `viewport`.
pub fn visible_rect(camera: &Camera, viewport: Size) -> Rect {
    let top_left = camera.screen_to_world(sqlly_diagram_geometry::ScreenPos::new(0.0, 0.0));
    let bottom_right = camera.screen_to_world(sqlly_diagram_geometry::ScreenPos::new(
        viewport.w.to_f64(),
        viewport.h.to_f64(),
    ));
    let margin = px(CULL_MARGIN / camera.zoom.max(f64::MIN_POSITIVE));
    Rect::from_corners(top_left, bottom_right).inflate(margin)
}

/// The background grid for a camera, or `None` below [`GRID_MIN_ZOOM`].
///
/// The grid lives in world space at [`GRID_BASE_SPACING`], doubled until it is
/// at least [`GRID_MIN_SCREEN_SPACING`] viewport pixels apart. `spacing` is
/// that world spacing times the zoom, and `offset` is where the first line
/// past the viewport's origin falls, so lines scale with zoom and stay locked
/// to world coordinates while panning.
pub fn grid_for(camera: &Camera, viewport: Size) -> Option<GridDraw> {
    let zoom = camera.zoom;
    if !(zoom.is_finite() && zoom >= GRID_MIN_ZOOM) || viewport.is_empty() {
        return None;
    }
    let mut world_spacing = GRID_BASE_SPACING;
    while world_spacing * zoom < GRID_MIN_SCREEN_SPACING {
        world_spacing *= 2.0;
    }
    let (pan_x, pan_y) = camera.pan.as_f64();
    Some(GridDraw {
        spacing: world_spacing * zoom,
        // Taking the modulo in world units keeps the line positions exact for
        // integer pan values; scaling afterwards gives the viewport offset.
        offset: (
            (-pan_x).rem_euclid(world_spacing) * zoom,
            (-pan_y).rem_euclid(world_spacing) * zoom,
        ),
        color: CARD_BORDER,
    })
}

/// A route-cache key: everything one route depends on. Both endpoint ports
/// (position and side, so a column reorder or a collapsed card counts), the
/// manual waypoints, a digest of the obstacle cards in the corridor, the
/// parallel bundle the edge belongs to, and the search budget. Two routes with
/// the same key are the same route, so a cache hit is always exact.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
struct RouteKey {
    relationship: RelationshipId,
    start: [i64; 3],
    end: [i64; 3],
    waypoints: u64,
    obstacles: u64,
    bundle: (u32, u32),
    cheap: bool,
}

/// One indexed region, with what is needed to tell whether it is current.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Placed {
    handle: RegionHandle,
    bounds: Rect,
    z: i32,
}

/// What a port region belongs to: a column on one card side, or a collapsed
/// card's side anchor (no column).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
struct PortKey {
    column: Option<ColumnId>,
    side: Side,
}

/// Everything indexed for one entity card.
#[derive(Clone, PartialEq, Eq, Debug)]
struct PlacedCard {
    card: Option<Placed>,
    ports: Vec<(PortKey, Placed)>,
    z: i32,
    draw_index: usize,
    collapsed: bool,
    columns: Vec<ColumnId>,
}

/// Everything indexed for one relationship edge.
#[derive(Clone, PartialEq, Eq, Debug)]
struct PlacedEdge {
    polyline: Arc<[Point]>,
    segments: Vec<RegionHandle>,
    corridor: Rect,
    cheap: bool,
}

/// Geometry caches shared between [`build_scene`] and the controller: the
/// world-space spatial index (culling + hit testing), the per-edge route
/// cache, the resolved visibility and the measured card sizes.
pub struct SceneCache {
    /// World-space regions for culling and hit testing. Read through
    /// [`SceneCache::hit`] and [`SceneCache::hits_in_rect`].
    pub(crate) index: SpatialIndex<HitOwner>,
    doc_fingerprint: u64,
    fingerprint: u64,
    doc_generation: Option<(DiagramId, u64)>,
    doc_generation_synced: Option<(DiagramId, u64, u64)>,
    fk_sources_fp: u64,
    fk_sources_valid: bool,
    fk_sources_by_entity: FastMap<EntityId, Vec<ColumnId>>,
    rels_structure_fp: u64,
    rels_structure_valid: bool,
    route_cache: FastMap<RouteKey, Arc<[Point]>>,
    cheap_route_cache: FastMap<RouteKey, Arc<[Point]>>,
    cheap_edges: Vec<RelationshipId>,
    /// The routes backing the current frame, relationship id ordered.
    pub(crate) routes: BTreeMap<RelationshipId, Arc<[Point]>>,
    /// Card rects this frame (drag previews applied, collapsed cards cut to
    /// the header).
    pub(crate) card_rects: BTreeMap<EntityId, Rect>,
    /// Note rects this frame.
    note_rects: BTreeMap<NoteId, Rect>,
    /// Area rects this frame.
    area_rects: BTreeMap<AreaId, Rect>,
    /// Expanded card sizes (layout override, else measured).
    sizes: FastMap<EntityId, Size>,
    /// Layout waypoints per relationship, in geometry points.
    waypoints: FastMap<RelationshipId, Vec<Point>>,
    /// Visible relationships per endpoint entity.
    incident: FastMap<EntityId, Vec<RelationshipId>>,
    /// Parallel bundle metadata `(rank, total)` per drawable relationship.
    bundles: FastMap<RelationshipId, (u32, u32)>,
    /// Cached nesting depth per area.
    area_depths: HashMap<AreaId, i32>,
    /// Cached deterministic entity draw order.
    draw_order_ids: Vec<EntityId>,
    size_cache: FastMap<EntityId, (u64, Size)>,
    entity_hash_scratch: Vec<(EntityId, u64)>,
    measurer: Option<Box<dyn TextMeasurer>>,
    measurer_epoch: u64,
    /// The visibility the last sync resolved.
    visibility: Visibility,
    /// The previews the last sync applied.
    previews: DragPreview,
    cards: FastMap<EntityId, PlacedCard>,
    notes: FastMap<NoteId, Placed>,
    areas: FastMap<AreaId, Placed>,
    edges: FastMap<RelationshipId, PlacedEdge>,
    handle_ids: Vec<HandleId>,
    handles: Vec<(HandleId, Placed)>,
    content_bounds_cache: Cell<Option<Option<Rect>>>,
    stats: SceneCacheStats,
}

impl Default for SceneCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SceneCache {
    /// An empty cache, measuring text with the fallback measurer.
    pub fn new() -> Self {
        SceneCache {
            index: SpatialIndex::new(),
            doc_fingerprint: 0,
            fingerprint: 0,
            doc_generation: None,
            doc_generation_synced: None,
            fk_sources_fp: 0,
            fk_sources_valid: false,
            fk_sources_by_entity: FastMap::default(),
            rels_structure_fp: 0,
            rels_structure_valid: false,
            route_cache: FastMap::default(),
            cheap_route_cache: FastMap::default(),
            cheap_edges: Vec::new(),
            routes: BTreeMap::new(),
            card_rects: BTreeMap::new(),
            note_rects: BTreeMap::new(),
            area_rects: BTreeMap::new(),
            sizes: FastMap::default(),
            waypoints: FastMap::default(),
            incident: FastMap::default(),
            bundles: FastMap::default(),
            area_depths: HashMap::new(),
            draw_order_ids: Vec::new(),
            size_cache: FastMap::default(),
            entity_hash_scratch: Vec::new(),
            measurer: None,
            measurer_epoch: 0,
            visibility: Visibility::default(),
            previews: DragPreview::default(),
            cards: FastMap::default(),
            notes: FastMap::default(),
            areas: FastMap::default(),
            edges: FastMap::default(),
            handle_ids: Vec::new(),
            handles: Vec::new(),
            content_bounds_cache: Cell::new(None),
            stats: SceneCacheStats::default(),
        }
    }

    /// Supplies a monotonic host generation counter for `id` so repeated
    /// frames on an unchanged document can skip full content fingerprinting in
    /// O(1).
    ///
    /// Callers using this hint must bump `generation` whenever `diagram` is
    /// mutated. Filter, visibility, measurer, and drag-preview changes are
    /// always hashed independently.
    pub fn set_doc_generation(&mut self, id: DiagramId, generation: u64) {
        self.doc_generation = Some((id, generation));
    }

    /// Clears any previously installed document generation hint, returning to
    /// full content fingerprinting on every sync.
    pub fn clear_doc_generation(&mut self) {
        self.doc_generation = None;
        self.doc_generation_synced = None;
    }

    /// Installs the host's text measurer (GPUI shaping, Canvas2D
    /// `measureText`, an SVG font table). Content-sized cards are re-measured
    /// on the next sync; layout overrides are unaffected.
    pub fn set_measurer(&mut self, measurer: Box<dyn TextMeasurer>) {
        self.size_cache.clear();
        self.measurer_epoch = self.measurer_epoch.wrapping_add(1);
        self.measurer = Some(measurer);
    }

    /// Drops the host measurer and returns to the fallback.
    pub fn clear_measurer(&mut self) {
        if self.measurer.take().is_some() {
            self.size_cache.clear();
            self.measurer_epoch = self.measurer_epoch.wrapping_add(1);
        }
    }

    /// Drops every cached route. Routes are keyed by everything they depend
    /// on, so this is only a memory measure — nothing can be served stale.
    pub fn invalidate_routes(&mut self) {
        self.route_cache.clear();
        self.cheap_route_cache.clear();
    }

    /// Drops only cheap drag-frame routes, preserving all full-quality cached
    /// routes for unaffected edges across drag release/commit transitions.
    pub fn evict_cheap_routes(&mut self) {
        self.cheap_route_cache.clear();
    }

    /// The topmost owner at a world point (ports > cards > edges), or `None`
    /// for the background. Within cards, notes beat entities beat areas, then
    /// the layout's `z_order` decides.
    pub fn hit(&self, world: Point) -> Option<(HitOwner, RegionKind)> {
        crate::controller::hit_test_owner(self, world)
    }

    /// The topmost owner at a world point, with the port side when it is one.
    pub fn hit_detailed(&self, world: Point) -> Option<HitInfo> {
        let hit = sqlly_diagram_geometry::hit_test(&self.index, world)?;
        let side = match hit.owner {
            HitOwner::CardPort(_, side) => Some(side),
            HitOwner::Port(entity, _) => self
                .cards
                .get(&entity)
                .and_then(|card| {
                    card.ports
                        .iter()
                        .find(|(_, placed)| placed.handle == hit.handle)
                })
                .map(|(key, _)| key.side),
            _ => None,
        };
        Some(HitInfo {
            owner: hit.owner,
            kind: hit.kind,
            side,
        })
    }

    /// Every owner intersecting a world rect, in hit priority order.
    pub fn hits_in_rect(&self, rect: Rect) -> Vec<(HitOwner, RegionKind)> {
        crate::controller::hits_in_rect_owners(self, rect)
    }

    /// Owners whose regions intersect a world rect.
    pub fn cull(&self, visible: Rect) -> BTreeSet<HitOwner> {
        let mut owners: BTreeSet<HitOwner> = BTreeSet::new();
        if visible.is_empty() {
            return owners;
        }
        for region in self.index.query_kind_rect_iter(RegionKind::Card, visible) {
            if region.bounds.intersects(visible) {
                owners.insert(region.owner);
            }
        }
        for region in self
            .index
            .query_kind_rect_iter(RegionKind::EdgeSegment, visible)
        {
            if region.bounds.intersects(visible) {
                owners.insert(region.owner);
            }
        }
        owners
    }

    /// The position of an entity card this frame (drag preview, else layout).
    pub fn card_position(&self, diagram: &Diagram, entity: EntityId) -> Option<Point> {
        self.card_rects
            .get(&entity)
            .map(|rect| rect.origin)
            .or_else(|| {
                diagram
                    .layout
                    .positions
                    .get(&entity)
                    .copied()
                    .map(geom_point)
            })
    }

    /// The world rect of a visible entity card this frame.
    pub fn card_rect(&self, entity: EntityId) -> Option<Rect> {
        self.card_rects.get(&entity).copied()
    }

    /// The card's effective size this frame (the header height alone when
    /// collapsed). Stable across a move drag, which makes it the base for
    /// snapping and ghosts.
    pub fn card_size(&self, entity: EntityId) -> Option<Size> {
        self.card_rects.get(&entity).map(|rect| rect.size)
    }

    /// The world rect of a visible note this frame.
    pub fn note_rect(&self, note: NoteId) -> Option<Rect> {
        self.note_rects.get(&note).copied()
    }

    /// The world rect of a visible area this frame.
    pub fn area_rect(&self, area: AreaId) -> Option<Rect> {
        self.area_rects.get(&area).copied()
    }

    /// The route backing a relationship this frame.
    pub fn route(&self, relationship: RelationshipId) -> Option<&[Point]> {
        self.routes.get(&relationship).map(AsRef::as_ref)
    }

    /// The manual waypoints a relationship routes through this frame: the
    /// in-flight edit when one is being dragged, else the layout's.
    pub fn effective_waypoints(&self, relationship: RelationshipId) -> &[Point] {
        self.previews
            .waypoints
            .get(&relationship)
            .or_else(|| self.waypoints.get(&relationship))
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    /// The visibility the last sync resolved.
    pub fn visibility(&self) -> &Visibility {
        &self.visibility
    }

    /// The visible entities, in entity id order.
    pub fn visible_entities(&self) -> impl Iterator<Item = EntityId> + '_ {
        self.card_rects.keys().copied()
    }

    /// The visible areas, in area id order.
    pub fn visible_areas(&self) -> impl Iterator<Item = AreaId> + '_ {
        self.area_rects.keys().copied()
    }

    /// The visible notes, in note id order.
    pub fn visible_notes(&self) -> impl Iterator<Item = NoteId> + '_ {
        self.note_rects.keys().copied()
    }

    /// The visible notes whose rect intersects `rect`.
    pub fn notes_in_rect(&self, rect: Rect) -> Vec<NoteId> {
        self.note_rects
            .iter()
            .filter(|(_, note_rect)| note_rect.intersects(rect))
            .map(|(note, _)| *note)
            .collect()
    }

    /// The smallest world rect covering every visible area, note, card and
    /// edge route.
    pub fn content_bounds(&self) -> Option<Rect> {
        if let Some(cached) = self.content_bounds_cache.get() {
            return cached;
        }
        let (mut min_x, mut min_y, mut max_x, mut max_y) =
            (Fixed::ZERO, Fixed::ZERO, Fixed::ZERO, Fixed::ZERO);
        let mut any = false;
        let mut grow = |x: Fixed, y: Fixed| {
            if !any {
                min_x = x;
                max_x = x;
                min_y = y;
                max_y = y;
                any = true;
            } else {
                min_x = min_x.min(x);
                max_x = max_x.max(x);
                min_y = min_y.min(y);
                max_y = max_y.max(y);
            }
        };
        for rect in self
            .area_rects
            .values()
            .chain(self.note_rects.values())
            .chain(self.card_rects.values())
        {
            if rect.is_empty() {
                continue;
            }
            grow(rect.min_x(), rect.min_y());
            grow(rect.max_x(), rect.max_y());
        }
        for polyline in self.routes.values() {
            for point in polyline.iter() {
                grow(point.x, point.y);
            }
        }
        let bounds =
            any.then(|| Rect::from_corners(Point::new(min_x, min_y), Point::new(max_x, max_y)));
        self.content_bounds_cache.set(Some(bounds));
        bounds
    }

    /// How much work the cache has done since it was created or last reset.
    pub fn stats(&self) -> SceneCacheStats {
        SceneCacheStats {
            regions: self.index.len(),
            ..self.stats
        }
    }

    /// Zeroes the work counters.
    pub fn reset_stats(&mut self) {
        self.stats = SceneCacheStats::default();
    }

    /// The port anchor for an entity's column on the card's right edge.
    ///
    /// The side is baked in, so a drag that starts on a left-edge port snaps
    /// its preview to the wrong edge; use
    /// [`port_anchor_on_side`](Self::port_anchor_on_side) with the side the
    /// hit test reported.
    #[deprecated(
        since = "0.1.0",
        note = "hardcodes the right side; use `port_anchor_on_side`"
    )]
    pub fn port_anchor(
        &self,
        diagram: &Diagram,
        entity: EntityId,
        column: ColumnId,
    ) -> Option<PortAnchor> {
        self.port_anchor_on_side(diagram, entity, column, Side::Right)
    }

    /// The port anchor for an entity's column on one card side: the row's
    /// center on that edge. `None` when the entity is not visible this frame
    /// or the column is not one of its columns.
    pub fn port_anchor_on_side(
        &self,
        diagram: &Diagram,
        entity: EntityId,
        column: ColumnId,
        side: Side,
    ) -> Option<PortAnchor> {
        let rect = self.card_rects.get(&entity).copied()?;
        let data = diagram.entities.get(&entity)?;
        let ordinal = data.columns.iter().position(|c| *c == column)?;
        Some(PortAnchor {
            entity,
            column: Some(column),
            position: port_position(rect, row_center_y(rect, ordinal), side),
            side,
        })
    }

    /// The side anchor of a collapsed card: the middle of one header edge.
    pub fn card_anchor(&self, entity: EntityId, side: Side) -> Option<PortAnchor> {
        let rect = self.card_rects.get(&entity).copied()?;
        let middle = rect.origin.y + rect.size.h / 2;
        Some(PortAnchor {
            entity,
            column: None,
            position: port_position(rect, middle, side),
            side,
        })
    }

    /// The hit rect of one interaction handle this frame.
    pub fn handle_bounds(&self, handle: &HandleId) -> Option<Rect> {
        self.handle_anchor(handle).map(centered_handle)
    }

    /// Rebuilds the index, route table and card rects when the fingerprint
    /// over `(diagram, filters, drag_positions)` changed. The legacy entry
    /// point: default visibility options and position previews only.
    pub fn sync(
        &mut self,
        diagram: &Diagram,
        filters: &ViewFilters,
        drag: &BTreeMap<EntityId, Point>,
    ) {
        if drag.is_empty() {
            self.sync_scene(diagram, filters, &EMPTY_VISIBILITY, &EMPTY_PREVIEW);
        } else {
            let previews = DragPreview::from_positions(drag);
            self.sync_scene(diagram, filters, &EMPTY_VISIBILITY, &previews);
        }
    }

    /// Brings every cache up to date with the document, the personal filters,
    /// the scene-side visibility options and the in-flight previews. Cheap
    /// when nothing changed; patches in place when only previews moved.
    pub fn sync_scene(
        &mut self,
        diagram: &Diagram,
        filters: &ViewFilters,
        options: &VisibilityOptions,
        previews: &DragPreview,
    ) {
        let non_doc_fp = non_document_fingerprint(self.measurer_epoch, filters, options);
        let generation_hit = matches!(
            (self.doc_generation, self.doc_generation_synced),
            (Some((gid, g)), Some((sid, sg, snon)))
                if gid == diagram.id && sid == gid && g == sg && snon == non_doc_fp
        );

        let (doc, rels_struct_fp) = if generation_hit {
            (self.doc_fingerprint, self.rels_structure_fp)
        } else {
            let res = self.compute_document_fingerprint(diagram, filters, options);
            if let Some((gid, g)) = self.doc_generation
                && gid == diagram.id
            {
                self.doc_generation_synced = Some((gid, g, non_doc_fp));
            }
            res
        };

        let mut hash = Hasher::new();
        hash.write_u64(doc);
        previews.hash_into(&mut hash);
        let state = hash.finish();
        if state == self.fingerprint {
            return;
        }

        if doc == self.doc_fingerprint {
            self.stats.incremental_syncs += 1;
            self.apply_previews(diagram, previews);
        } else {
            self.stats.full_rebuilds += 1;
            self.rebuild(diagram, filters, options, previews, rels_struct_fp);
        }
        self.doc_fingerprint = doc;
        self.fingerprint = state;
        if !(self.previews.is_empty() && previews.is_empty()) {
            self.previews.clone_from(previews);
        }
    }

    /// Which handles to index. Re-placing them when their anchors moved is
    /// part of every sync, so a dragged frame's grips follow it.
    pub fn set_handles(&mut self, handles: &[HandleId]) {
        if self.handle_ids != handles {
            self.handle_ids.clear();
            self.handle_ids.extend_from_slice(handles);
            self.refresh_handles();
        }
    }

    // ---- fingerprinting -----------------------------------------------------

    fn compute_document_fingerprint(
        &mut self,
        diagram: &Diagram,
        filters: &ViewFilters,
        options: &VisibilityOptions,
    ) -> (u64, u64) {
        // First hash relationships to check whether `fk_sources_by_entity` or
        // relationship topology changed.
        let mut fk_hash = Hasher::new();
        let mut rel_struct_hash = Hasher::new();
        for (id, relationship) in &diagram.relationships {
            rel_struct_hash.write_id(&id.as_uuid());
            rel_struct_hash.write_id(&relationship.source_entity.as_uuid());
            rel_struct_hash.write_id(&relationship.target_entity.as_uuid());
            rel_struct_hash.write_usize(relationship.column_pairs.len());

            if !relationship.column_pairs.is_empty() {
                fk_hash.write_id(&relationship.source_entity.as_uuid());
                fk_hash.write_usize(relationship.column_pairs.len());
                for (source, target) in &relationship.column_pairs {
                    fk_hash.write_id(&source.as_uuid());
                    rel_struct_hash.write_id(&source.as_uuid());
                    rel_struct_hash.write_id(&target.as_uuid());
                }
            }
        }
        let fk_fp = fk_hash.finish();
        let rels_struct_fp = rel_struct_hash.finish();

        if !self.fk_sources_valid || fk_fp != self.fk_sources_fp {
            self.fk_sources_by_entity.clear();
            for relationship in diagram.relationships.values() {
                if relationship.column_pairs.is_empty() {
                    continue;
                }
                let entry = self
                    .fk_sources_by_entity
                    .entry(relationship.source_entity)
                    .or_default();
                for &(source, _) in &relationship.column_pairs {
                    entry.push(source);
                }
            }
            self.fk_sources_fp = fk_fp;
            self.fk_sources_valid = true;
        }

        let mut hash = Hasher::new();
        hash.write_u64(self.measurer_epoch);

        for (id, schema) in &diagram.schemas {
            hash.write_id(&id.as_uuid());
            hash.write_str(&schema.name);
        }

        let record_entity_hashes = diagram.layout.sizes.len() < diagram.entities.len();
        if record_entity_hashes {
            self.entity_hash_scratch.clear();
            if self.entity_hash_scratch.capacity() < diagram.entities.len() {
                self.entity_hash_scratch
                    .reserve(diagram.entities.len() - self.entity_hash_scratch.len());
            }
        }
        let mut last_schema: Option<(SchemaId, Option<&str>)> = None;

        hash.write_usize(diagram.entities.len());
        for (id, entity) in &diagram.entities {
            let schema_name = match last_schema {
                Some((sid, name)) if sid == entity.schema => name,
                _ => {
                    let name = diagram.schemas.get(&entity.schema).map(|s| s.name.as_str());
                    last_schema = Some((entity.schema, name));
                    name
                }
            };
            let fk_cols = self
                .fk_sources_by_entity
                .get(id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let mut entity_hash = Hasher::new();
            hash_entity(&mut entity_hash, schema_name, entity, fk_cols);
            let entity_hash = entity_hash.finish();
            if record_entity_hashes {
                self.entity_hash_scratch.push((*id, entity_hash));
            }
            hash.write_id(&id.as_uuid());
            hash.write_u64(entity_hash);
        }

        hash.write_usize(diagram.layout.display_modes.len());
        for (id, mode) in &diagram.layout.display_modes {
            hash.write_id(&id.as_uuid());
            match mode {
                DisplayMode::Compact => hash.write_u8(1),
                DisplayMode::Expanded => hash.write_u8(2),
            }
        }
        hash.write_usize(diagram.layout.sizes.len());
        for (id, size) in &diagram.layout.sizes {
            hash.write_id(&id.as_uuid());
            hash.write_i64(size.w.0);
            hash.write_i64(size.h.0);
        }
        hash.write_usize(diagram.layout.positions.len());
        for (id, position) in &diagram.layout.positions {
            hash.write_id(&id.as_uuid());
            hash.write_i64(position.x.0);
            hash.write_i64(position.y.0);
        }
        hash.write_usize(diagram.layout.z_order.len());
        for id in &diagram.layout.z_order {
            hash.write_id(&id.as_uuid());
        }

        hash.write_u64(rels_struct_fp);
        hash.write_usize(diagram.layout.edge_waypoints.len());
        for (id, points) in &diagram.layout.edge_waypoints {
            hash.write_id(&id.as_uuid());
            hash.write_usize(points.len());
            for point in points {
                hash.write_i64(point.x.0);
                hash.write_i64(point.y.0);
            }
        }

        for (id, note) in &diagram.notes {
            hash.write_id(&id.as_uuid());
            hash.write_rect(geom_rect(note.rect));
        }
        for (id, area) in &diagram.areas {
            hash.write_id(&id.as_uuid());
            hash.write_rect(geom_rect(area.rect));
            hash.write_bool(area.collapsed);
            match area.parent {
                Some(parent) => {
                    hash.write_bool(true);
                    hash.write_id(&parent.as_uuid());
                }
                None => hash.write_bool(false),
            }
            hash.write_usize(area.members.len());
            for member in &area.members {
                hash.write_id(&member.as_uuid());
            }
        }

        hash_non_doc_filters(&mut hash, filters, options);
        (hash.finish(), rels_struct_fp)
    }

    // ---- sync paths ---------------------------------------------------------

    /// The document changed: resolve everything again. Cold builds and large
    /// changes STR bulk-load the spatial index; small commits (such as a card
    /// drag release) patch only the affected cards and edges in place.
    fn rebuild(
        &mut self,
        diagram: &Diagram,
        filters: &ViewFilters,
        options: &VisibilityOptions,
        previews: &DragPreview,
        rels_struct_fp: u64,
    ) {
        self.content_bounds_cache.set(None);
        let old_hidden_rels = std::mem::take(&mut self.visibility.hidden_relationships);
        self.visibility = effective_visibility(diagram, filters, options);
        self.refresh_sizes(diagram);
        let old_waypoints = std::mem::take(&mut self.waypoints);
        self.refresh_waypoints(diagram);
        self.draw_order_ids = draw_order(diagram);
        self.area_depths = crate::visibility::area_depths(diagram, MAX_AREA_DEPTH);

        let mut desired_cards: Vec<(EntityId, Rect, bool, i32, usize)> =
            Vec::with_capacity(diagram.entities.len());
        let mut new_card_rects: BTreeMap<EntityId, Rect> = BTreeMap::new();
        for (stack, &id) in self.draw_order_ids.iter().enumerate() {
            if !self.visibility.entity_visible(id) {
                continue;
            }
            let Some(rect) = self.card_rect_from(diagram, id, previews) else {
                continue;
            };
            let z = ENTITY_Z + (stack as i32).min(NOTE_Z - ENTITY_Z - 1);
            desired_cards.push((id, rect, is_collapsed(diagram, id), z, stack));
            new_card_rects.insert(id, rect);
        }

        // Count how many cards changed relative to the existing spatial index.
        let mut changed_count = 0usize;
        let mut entity_set_changed = new_card_rects.len() != self.card_rects.len();
        for &(id, rect, collapsed, z, _) in &desired_cards {
            let columns = diagram
                .entities
                .get(&id)
                .map(|e| e.columns.as_slice())
                .unwrap_or(&[]);
            match self.cards.get(&id) {
                Some(card)
                    if card.card.is_some_and(|p| p.bounds == rect)
                        && card.z == z
                        && card.collapsed == collapsed
                        && card.columns == columns => {}
                Some(_) => {
                    changed_count += 1;
                }
                None => {
                    changed_count += 1;
                    entity_set_changed = true;
                }
            }
        }
        let removed_count = self
            .cards
            .keys()
            .filter(|id| !new_card_rects.contains_key(*id))
            .count();
        if removed_count > 0 {
            changed_count += removed_count;
            entity_set_changed = true;
        }

        let use_bulk = self.index.is_empty()
            || (changed_count > 0 && changed_count * 2 > self.cards.len().max(1));

        if use_bulk {
            self.rebuild_bulk(
                diagram,
                previews,
                desired_cards,
                new_card_rects,
                rels_struct_fp,
            );
            return;
        }

        // Incremental document rebuild (e.g. single-card drag commit):
        // collect changed entities and their old+new obstacle rects.
        let mut changed_entities: Vec<EntityId> = Vec::with_capacity(changed_count);
        let mut changed_obstacle_rects: Vec<Rect> = Vec::with_capacity(changed_count * 2);
        for (&id, &old_rect) in &self.card_rects {
            match new_card_rects.get(&id) {
                Some(&new_rect) if new_rect == old_rect => {}
                Some(&new_rect) => {
                    changed_obstacle_rects.push(old_rect);
                    changed_obstacle_rects.push(new_rect);
                    changed_entities.push(id);
                }
                None => {
                    changed_obstacle_rects.push(old_rect);
                    changed_entities.push(id);
                }
            }
        }
        for &(id, rect, collapsed, z, _) in &desired_cards {
            let columns = diagram
                .entities
                .get(&id)
                .map(|e| e.columns.as_slice())
                .unwrap_or(&[]);
            if !self.card_rects.contains_key(&id) {
                changed_obstacle_rects.push(rect);
                changed_entities.push(id);
            } else if let Some(card) = self.cards.get(&id)
                && (card.collapsed != collapsed || card.columns != columns || card.z != z)
                && !changed_entities.contains(&id)
            {
                changed_entities.push(id);
            }
        }

        self.card_rects = new_card_rects;
        self.sync_cards(diagram, &desired_cards);

        let mut note_rects: BTreeMap<NoteId, Rect> = BTreeMap::new();
        for note in diagram.notes.values() {
            let rect = previews
                .notes
                .get(&note.id)
                .copied()
                .unwrap_or_else(|| geom_rect(note.rect));
            note_rects.insert(note.id, rect);
        }
        self.note_rects = note_rects;

        let mut area_rects: BTreeMap<AreaId, Rect> = BTreeMap::new();
        for area in diagram.areas.values() {
            if !self.visibility.area_visible(area.id) {
                continue;
            }
            let rect = previews
                .areas
                .get(&area.id)
                .copied()
                .unwrap_or_else(|| geom_rect(area.rect));
            area_rects.insert(area.id, rect);
        }
        self.area_rects = area_rects;

        self.sync_notes();
        self.sync_areas();

        let cheap = !previews.is_empty();
        let full_rel_sync = entity_set_changed
            || !self.rels_structure_valid
            || self.rels_structure_fp != rels_struct_fp
            || self.visibility.hidden_relationships != old_hidden_rels;

        if full_rel_sync {
            self.sync_incident_and_bundles(diagram);
            self.rels_structure_fp = rels_struct_fp;
            self.rels_structure_valid = true;
            let routes = self.routes_for_all(diagram, previews, cheap);
            self.sync_edges(routes, cheap);
        } else {
            let mut dirty: BTreeSet<RelationshipId> = BTreeSet::new();
            for id in &changed_entities {
                if let Some(inc) = self.incident.get(id) {
                    dirty.extend(inc.iter().copied());
                }
            }
            for (id, points) in &self.waypoints {
                if old_waypoints.get(id) != Some(points) {
                    dirty.insert(*id);
                }
            }
            for id in old_waypoints.keys() {
                if !self.waypoints.contains_key(id) {
                    dirty.insert(*id);
                }
            }
            for (id, points) in &previews.waypoints {
                if self.previews.waypoints.get(id) != Some(points) {
                    dirty.insert(*id);
                }
            }
            for id in self.previews.waypoints.keys() {
                if !previews.waypoints.contains_key(id) {
                    dirty.insert(*id);
                }
            }
            if !cheap && !self.cheap_edges.is_empty() {
                dirty.extend(self.cheap_edges.drain(..));
            }
            if !changed_obstacle_rects.is_empty() {
                for (&rel_id, edge) in &self.edges {
                    if edge.cheap != cheap
                        || changed_obstacle_rects
                            .iter()
                            .any(|r| edge.corridor.intersects(*r))
                    {
                        dirty.insert(rel_id);
                    }
                }
            } else {
                for (&rel_id, edge) in &self.edges {
                    if edge.cheap != cheap {
                        dirty.insert(rel_id);
                    }
                }
            }
            self.update_dirty_routes(diagram, previews, &dirty, cheap);
        }
        self.refresh_handles();
    }

    /// Cold / bulk rebuild: STR bulk-loads the spatial index instead of
    /// inserting tens of thousands of regions one by one.
    fn rebuild_bulk(
        &mut self,
        diagram: &Diagram,
        previews: &DragPreview,
        desired_cards: Vec<(EntityId, Rect, bool, i32, usize)>,
        new_card_rects: BTreeMap<EntityId, Rect>,
        rels_struct_fp: u64,
    ) {
        let old_region_count = self.index.len() as u64;
        self.card_rects = new_card_rects;

        let mut note_rects: BTreeMap<NoteId, Rect> = BTreeMap::new();
        for note in diagram.notes.values() {
            let rect = previews
                .notes
                .get(&note.id)
                .copied()
                .unwrap_or_else(|| geom_rect(note.rect));
            note_rects.insert(note.id, rect);
        }
        self.note_rects = note_rects;

        let mut area_rects: BTreeMap<AreaId, Rect> = BTreeMap::new();
        for area in diagram.areas.values() {
            if !self.visibility.area_visible(area.id) {
                continue;
            }
            let rect = previews
                .areas
                .get(&area.id)
                .copied()
                .unwrap_or_else(|| geom_rect(area.rect));
            area_rects.insert(area.id, rect);
        }
        self.area_rects = area_rects;

        self.sync_incident_and_bundles(diagram);
        self.rels_structure_fp = rels_struct_fp;
        self.rels_structure_valid = true;

        // Phase 1: bulk-load only entity card bounds so `route_obstacles` can
        // query the STR-packed `cards` R-tree during initial routing.
        self.index.replace_bulk_with_z(
            desired_cards
                .iter()
                .map(|&(id, rect, _, z, _)| (HitOwner::Entity(id), RegionKind::Card, rect, z)),
        );

        // Phase 2: route all drawable relationships using the card R-tree.
        let cheap = !previews.is_empty();
        self.cheap_edges.clear();
        let routed = self.routes_for_all(diagram, previews, cheap);
        self.routes.clear();
        self.edges.clear();
        self.edges.reserve(routed.len());
        let mut total_segments = 0usize;
        for (id, (polyline, corridor)) in routed {
            let seg_cap = polyline.len().saturating_sub(1);
            total_segments += seg_cap;
            if cheap {
                self.cheap_edges.push(id);
            }
            self.routes.insert(id, Arc::clone(&polyline));
            self.edges.insert(
                id,
                PlacedEdge {
                    polyline,
                    segments: Vec::with_capacity(seg_cap),
                    corridor,
                    cheap,
                },
            );
        }

        // Phase 3: assemble every region (cards, ports, notes, areas, edge
        // segments, handles) in deterministic order and STR bulk-load once.
        let mut total_ports = 0usize;
        for &(id, _, collapsed, _, _) in &desired_cards {
            if collapsed {
                total_ports += 2;
            } else if let Some(entity) = diagram.entities.get(&id) {
                total_ports += entity.columns.len() * 2;
            }
        }
        let approx_total = desired_cards.len()
            + total_ports
            + self.note_rects.len()
            + self.area_rects.len()
            + total_segments
            + self.handle_ids.len();
        let mut all_regions: Vec<(HitOwner, RegionKind, Rect, i32)> =
            Vec::with_capacity(approx_total);

        let mut u_min_x = Fixed::ZERO;
        let mut u_min_y = Fixed::ZERO;
        let mut u_max_x = Fixed::ZERO;
        let mut u_max_y = Fixed::ZERO;
        let mut any_bounds = false;
        let mut push_region = |owner: HitOwner, kind: RegionKind, bounds: Rect, z: i32| {
            if !any_bounds {
                u_min_x = bounds.min_x();
                u_max_x = bounds.max_x();
                u_min_y = bounds.min_y();
                u_max_y = bounds.max_y();
                any_bounds = true;
            } else {
                u_min_x = u_min_x.min(bounds.min_x());
                u_max_x = u_max_x.max(bounds.max_x());
                u_min_y = u_min_y.min(bounds.min_y());
                u_max_y = u_max_y.max(bounds.max_y());
            }
            all_regions.push((owner, kind, bounds, z));
        };

        self.cards.clear();
        self.cards.reserve(desired_cards.len());
        for &(id, rect, collapsed, z, draw_index) in &desired_cards {
            let Some(entity) = diagram.entities.get(&id) else {
                continue;
            };
            let columns = entity.columns.as_slice();
            push_region(HitOwner::Entity(id), RegionKind::Card, rect, z);
            let port_cap = if collapsed { 2 } else { columns.len() * 2 };
            if collapsed {
                let half_w = PX_CARD_ANCHOR_HALF_WIDTH;
                let half_h = rect.size.h / 2;
                let middle = rect.origin.y + half_h;
                for side in [Side::Left, Side::Right] {
                    let x = port_position(rect, middle, side).x;
                    let bounds = Rect::new(
                        Point::new(x - half_w, middle - half_h),
                        Size::new(half_w + half_w, half_h + half_h),
                    );
                    push_region(HitOwner::CardPort(id, side), RegionKind::Port, bounds, z);
                }
            } else {
                let half = PX_PORT_HALF_WIDTH;
                let row_half = PX_ROW_HALF;
                for (ordinal, &column) in columns.iter().enumerate() {
                    let row_y = row_center_y(rect, ordinal);
                    for side in [Side::Left, Side::Right] {
                        let x = port_position(rect, row_y, side).x;
                        let bounds = Rect::new(
                            Point::new(x - half, row_y - row_half),
                            Size::new(half + half, row_half + row_half),
                        );
                        push_region(HitOwner::Port(id, column), RegionKind::Port, bounds, z);
                    }
                }
            }
            self.cards.insert(
                id,
                PlacedCard {
                    card: None,
                    ports: Vec::with_capacity(port_cap),
                    z,
                    draw_index,
                    collapsed,
                    columns: columns.to_vec(),
                },
            );
        }

        self.notes.clear();
        self.notes.reserve(self.note_rects.len());
        for (index, (&id, &rect)) in self.note_rects.iter().enumerate() {
            let z = NOTE_Z.saturating_add(index as i32);
            push_region(HitOwner::Note(id), RegionKind::Card, rect, z);
        }

        self.areas.clear();
        self.areas.reserve(self.area_rects.len());
        for (&id, &rect) in &self.area_rects {
            let z = AREA_Z + self.area_depths.get(&id).copied().unwrap_or(0);
            push_region(HitOwner::Area(id), RegionKind::Card, rect, z);
        }

        for (&id, polyline) in &self.routes {
            for segment in polyline.windows(2) {
                if segment[0] == segment[1] {
                    continue;
                }
                let bounds = Rect::spanning_segment(segment[0], segment[1], PX_EDGE_HIT_HALF);
                push_region(
                    HitOwner::Relationship(id),
                    RegionKind::EdgeSegment,
                    bounds,
                    0,
                );
            }
        }

        self.handles.clear();
        let mut handle_order: Vec<HandleId> = Vec::with_capacity(self.handle_ids.len());
        for &id in &self.handle_ids {
            if let Some(anchor) = self.handle_anchor(&id) {
                let bounds = centered_handle(anchor);
                push_region(HitOwner::Handle(id), RegionKind::Port, bounds, HANDLE_Z);
                handle_order.push(id);
            }
        }

        let new_region_count = all_regions.len() as u64;
        self.index.replace_bulk_with_z(all_regions);
        self.stats.index_removes += old_region_count;
        self.stats.index_inserts += new_region_count;

        if !any_bounds {
            return;
        }
        let universe =
            Rect::from_corners(Point::new(u_min_x, u_min_y), Point::new(u_max_x, u_max_y));
        let mut handle_map: HashMap<HandleId, Placed> = HashMap::with_capacity(handle_order.len());
        for r in self.index.query_rect_iter(universe) {
            let placed = Placed {
                handle: r.handle,
                bounds: r.bounds,
                z: r.z_order,
            };
            match r.owner {
                HitOwner::Entity(id) => {
                    if let Some(card) = self.cards.get_mut(&id) {
                        card.card = Some(placed);
                    }
                }
                HitOwner::Port(id, column) => {
                    if let (Some(card), Some(card_rect)) =
                        (self.cards.get_mut(&id), self.card_rects.get(&id))
                    {
                        let cx = r.bounds.center().x;
                        let side =
                            if (cx - card_rect.min_x()).abs() <= (cx - card_rect.max_x()).abs() {
                                Side::Left
                            } else {
                                Side::Right
                            };
                        card.ports.push((
                            PortKey {
                                column: Some(column),
                                side,
                            },
                            placed,
                        ));
                    }
                }
                HitOwner::CardPort(id, side) => {
                    if let Some(card) = self.cards.get_mut(&id) {
                        card.ports.push((PortKey { column: None, side }, placed));
                    }
                }
                HitOwner::Note(id) => {
                    self.notes.insert(id, placed);
                }
                HitOwner::Area(id) => {
                    self.areas.insert(id, placed);
                }
                HitOwner::Relationship(id) => {
                    if let Some(edge) = self.edges.get_mut(&id) {
                        edge.segments.push(r.handle);
                    }
                }
                HitOwner::Handle(id) => {
                    handle_map.insert(id, placed);
                }
            }
        }
        for id in handle_order {
            if let Some(placed) = handle_map.remove(&id) {
                self.handles.push((id, placed));
            }
        }
    }

    /// Reconciles the indexed note regions with this frame's note rects.
    /// Later ids stack above earlier ones, matching the draw order.
    fn sync_notes(&mut self) {
        let stale: Vec<NoteId> = self
            .notes
            .keys()
            .copied()
            .filter(|id| !self.note_rects.contains_key(id))
            .collect();
        for id in stale {
            if let Some(old) = self.notes.remove(&id) {
                self.remove(old.handle);
            }
        }
        let desired: Vec<(NoteId, Rect, i32)> = self
            .note_rects
            .iter()
            .enumerate()
            .map(|(index, (id, rect))| (*id, *rect, NOTE_Z.saturating_add(index as i32)))
            .collect();
        for (id, rect, z) in desired {
            if self
                .notes
                .get(&id)
                .is_none_or(|old| old.bounds != rect || old.z != z)
            {
                let placed = self.place_single(HitOwner::Note(id), RegionKind::Card, rect, z);
                if let Some(old) = self.notes.insert(id, placed) {
                    self.remove(old.handle);
                }
            }
        }
    }

    /// Reconciles the indexed area regions: a nested area stacks one above
    /// its parent, so picking inside both takes the child.
    fn sync_areas(&mut self) {
        let stale: Vec<AreaId> = self
            .areas
            .keys()
            .copied()
            .filter(|id| !self.area_rects.contains_key(id))
            .collect();
        for id in stale {
            if let Some(old) = self.areas.remove(&id) {
                self.remove(old.handle);
            }
        }
        let desired: Vec<(AreaId, Rect, i32)> = self
            .area_rects
            .iter()
            .map(|(id, rect)| {
                (
                    *id,
                    *rect,
                    AREA_Z + self.area_depths.get(id).copied().unwrap_or(0),
                )
            })
            .collect();
        for (id, rect, z) in desired {
            if self
                .areas
                .get(&id)
                .is_none_or(|old| old.bounds != rect || old.z != z)
            {
                let placed = self.place_single(HitOwner::Area(id), RegionKind::Card, rect, z);
                if let Some(old) = self.areas.insert(id, placed) {
                    self.remove(old.handle);
                }
            }
        }
    }

    /// Only the previews moved: re-place ONLY what they touch and reroute ONLY
    /// the relationships they can affect, mutating `routes` and `edges` in
    /// place with zero whole-map clones.
    fn apply_previews(&mut self, diagram: &Diagram, previews: &DragPreview) {
        let mut dirty: BTreeSet<RelationshipId> = BTreeSet::new();
        let mut moved: Vec<EntityId> = Vec::new();
        let mut any_geometry_changed = false;

        // Gather ONLY entity IDs touched by the previous or current preview.
        let mut candidate_entities: Vec<EntityId> = Vec::with_capacity(
            previews.positions.len()
                + previews.sizes.len()
                + self.previews.positions.len()
                + self.previews.sizes.len(),
        );
        candidate_entities.extend(previews.positions.keys().copied());
        candidate_entities.extend(previews.sizes.keys().copied());
        candidate_entities.extend(self.previews.positions.keys().copied());
        candidate_entities.extend(self.previews.sizes.keys().copied());
        candidate_entities.sort_unstable();
        candidate_entities.dedup();

        for id in candidate_entities {
            if !self.card_rects.contains_key(&id) {
                continue;
            }
            let Some(rect) = self.card_rect_from(diagram, id, previews) else {
                continue;
            };
            if self.card_rects.get(&id) != Some(&rect) {
                any_geometry_changed = true;
                if let Some(old) = self.card_rects.insert(id, rect) {
                    self.mark_nearby_dirty(old, &mut dirty);
                }
                self.mark_nearby_dirty(rect, &mut dirty);
                moved.push(id);
            }
        }
        for id in moved {
            if let Some(inc) = self.incident.get(&id) {
                dirty.extend(inc.iter().copied());
            }
            let Some(rect) = self.card_rects.get(&id).copied() else {
                continue;
            };
            let (z, draw_index) = self
                .cards
                .get(&id)
                .map_or((ENTITY_Z, 0), |card| (card.z, card.draw_index));
            let columns = diagram
                .entities
                .get(&id)
                .map(|entity| entity.columns.as_slice())
                .unwrap_or(&[]);
            self.place_card(id, rect, is_collapsed(diagram, id), columns, z, draw_index);
        }

        // Gather ONLY notes touched by previous or current preview.
        if !previews.notes.is_empty() || !self.previews.notes.is_empty() {
            let mut candidate_notes: Vec<NoteId> =
                Vec::with_capacity(previews.notes.len() + self.previews.notes.len());
            candidate_notes.extend(previews.notes.keys().copied());
            candidate_notes.extend(self.previews.notes.keys().copied());
            candidate_notes.sort_unstable();
            candidate_notes.dedup();
            for id in candidate_notes {
                let Some(note) = diagram.notes.get(&id) else {
                    continue;
                };
                let rect = previews
                    .notes
                    .get(&id)
                    .copied()
                    .unwrap_or_else(|| geom_rect(note.rect));
                if self.note_rects.insert(id, rect) != Some(rect) {
                    any_geometry_changed = true;
                    let z = self.notes.get(&id).map_or(NOTE_Z, |placed| placed.z);
                    let placed = self.place_single(HitOwner::Note(id), RegionKind::Card, rect, z);
                    if let Some(old) = self.notes.insert(id, placed) {
                        self.remove(old.handle);
                    }
                }
            }
        }

        // Gather ONLY areas touched by previous or current preview.
        if !previews.areas.is_empty() || !self.previews.areas.is_empty() {
            let mut candidate_areas: Vec<AreaId> =
                Vec::with_capacity(previews.areas.len() + self.previews.areas.len());
            candidate_areas.extend(previews.areas.keys().copied());
            candidate_areas.extend(self.previews.areas.keys().copied());
            candidate_areas.sort_unstable();
            candidate_areas.dedup();
            for id in candidate_areas {
                if !self.visibility.area_visible(id) {
                    continue;
                }
                let Some(area) = diagram.areas.get(&id) else {
                    continue;
                };
                let rect = previews
                    .areas
                    .get(&id)
                    .copied()
                    .unwrap_or_else(|| geom_rect(area.rect));
                if self.area_rects.insert(id, rect) != Some(rect) {
                    any_geometry_changed = true;
                    let z = self.areas.get(&id).map_or(AREA_Z, |placed| placed.z);
                    let placed = self.place_single(HitOwner::Area(id), RegionKind::Card, rect, z);
                    if let Some(old) = self.areas.insert(id, placed) {
                        self.remove(old.handle);
                    }
                }
            }
        }

        for (id, points) in &previews.waypoints {
            if self.previews.waypoints.get(id) != Some(points) {
                dirty.insert(*id);
            }
        }
        for id in self.previews.waypoints.keys() {
            if !previews.waypoints.contains_key(id) {
                dirty.insert(*id);
            }
        }

        let cheap = !previews.is_empty();
        if !cheap && !self.cheap_edges.is_empty() {
            dirty.extend(self.cheap_edges.drain(..));
        }

        if !dirty.is_empty() {
            any_geometry_changed = true;
            self.update_dirty_routes(diagram, previews, &dirty, cheap);
        }
        if any_geometry_changed {
            self.content_bounds_cache.set(None);
        }
        self.refresh_handles();
    }

    fn refresh_sizes(&mut self, diagram: &Diagram) {
        let measurer: &dyn TextMeasurer = self.measurer.as_deref().unwrap_or(&FALLBACK_MEASURER);
        let mut sizes: FastMap<EntityId, Size> =
            FastMap::with_capacity_and_hasher(diagram.entities.len(), Default::default());
        let scratch_matches = self.entity_hash_scratch.len() == diagram.entities.len();
        for (idx, (id, entity)) in diagram.entities.iter().enumerate() {
            let size = match diagram.layout.sizes.get(id) {
                Some(size) => sanitize_size(geom_size(*size)),
                None => {
                    let key = if scratch_matches && self.entity_hash_scratch[idx].0 == *id {
                        self.entity_hash_scratch[idx].1
                    } else {
                        let schema_name =
                            diagram.schemas.get(&entity.schema).map(|s| s.name.as_str());
                        let fk_cols = self
                            .fk_sources_by_entity
                            .get(id)
                            .map(Vec::as_slice)
                            .unwrap_or(&[]);
                        let mut h = Hasher::new();
                        hash_entity(&mut h, schema_name, entity, fk_cols);
                        h.finish()
                    };
                    match self.size_cache.get(id) {
                        Some((cached_key, size)) if *cached_key == key => *size,
                        _ => {
                            let fk_cols = self
                                .fk_sources_by_entity
                                .get(id)
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            let size =
                                measured_card_size_with_fk(entity, diagram, measurer, fk_cols);
                            self.size_cache.insert(*id, (key, size));
                            size
                        }
                    }
                }
            };
            sizes.insert(*id, size);
        }
        self.sizes = sizes;
        self.size_cache
            .retain(|id, _| diagram.entities.contains_key(id));
    }

    fn refresh_waypoints(&mut self, diagram: &Diagram) {
        self.waypoints.clear();
        if diagram.layout.edge_waypoints.is_empty() {
            return;
        }
        self.waypoints.reserve(diagram.layout.edge_waypoints.len());
        for (id, points) in &diagram.layout.edge_waypoints {
            self.waypoints
                .insert(*id, points.iter().map(|p| geom_point(*p)).collect());
        }
    }

    fn card_rect_from(
        &self,
        diagram: &Diagram,
        id: EntityId,
        previews: &DragPreview,
    ) -> Option<Rect> {
        let mut size = *self.sizes.get(&id)?;
        if let Some(preview) = previews.sizes.get(&id) {
            size = sanitize_size(*preview);
        }
        if is_collapsed(diagram, id) {
            size = Size::new(size.w, PX_HEADER_HEIGHT);
        }
        let position = previews
            .positions
            .get(&id)
            .copied()
            .or_else(|| diagram.layout.positions.get(&id).copied().map(geom_point))
            .unwrap_or_default();
        Some(Rect::new(position, size))
    }

    fn sync_incident_and_bundles(&mut self, diagram: &Diagram) {
        let mut incident: FastMap<EntityId, Vec<RelationshipId>> =
            FastMap::with_capacity_and_hasher(self.card_rects.len(), Default::default());
        let mut grouped: FastMap<(EntityId, EntityId), Vec<RelationshipId>> =
            FastMap::with_capacity_and_hasher(diagram.relationships.len(), Default::default());
        for (id, relationship) in &diagram.relationships {
            if !self.relationship_drawable(id, relationship) {
                continue;
            }
            incident
                .entry(relationship.source_entity)
                .or_default()
                .push(*id);
            if relationship.target_entity != relationship.source_entity {
                incident
                    .entry(relationship.target_entity)
                    .or_default()
                    .push(*id);
            }
            grouped
                .entry(bundle_key(
                    relationship.source_entity,
                    relationship.target_entity,
                ))
                .or_default()
                .push(*id);
        }
        self.incident = incident;
        self.bundles.clear();
        self.bundles.reserve(diagram.relationships.len());
        for peers in grouped.values() {
            let total = peers.len() as u32;
            for (rank, &rel_id) in peers.iter().enumerate() {
                self.bundles.insert(rel_id, (rank as u32, total));
            }
        }
    }

    fn relationship_drawable(&self, id: &RelationshipId, relationship: &Relationship) -> bool {
        self.visibility.relationship_visible(*id)
            && self.card_rects.contains_key(&relationship.source_entity)
            && self.card_rects.contains_key(&relationship.target_entity)
    }

    fn sync_cards(&mut self, diagram: &Diagram, desired: &[(EntityId, Rect, bool, i32, usize)]) {
        let stale: Vec<EntityId> = self
            .cards
            .keys()
            .copied()
            .filter(|id| !self.card_rects.contains_key(id))
            .collect();
        for id in stale {
            self.unplace_card(id);
        }
        for &(id, rect, collapsed, z, draw_index) in desired {
            let Some(columns) = diagram
                .entities
                .get(&id)
                .map(|entity| entity.columns.as_slice())
            else {
                continue;
            };
            let current = self.cards.get(&id).is_some_and(|card| {
                card.card.is_some_and(|placed| placed.bounds == rect)
                    && card.z == z
                    && card.collapsed == collapsed
                    && card.columns == columns
            });
            if !current {
                self.place_card(id, rect, collapsed, columns, z, draw_index);
            } else if let Some(card) = self.cards.get_mut(&id) {
                card.draw_index = draw_index;
            }
        }
    }

    fn sync_edges(&mut self, routed: BTreeMap<RelationshipId, (Arc<[Point]>, Rect)>, cheap: bool) {
        let stale: Vec<RelationshipId> = self
            .edges
            .keys()
            .copied()
            .filter(|id| !routed.contains_key(id))
            .collect();
        for id in stale {
            if let Some(edge) = self.edges.remove(&id) {
                for handle in edge.segments {
                    self.remove(handle);
                }
            }
            self.routes.remove(&id);
        }
        self.cheap_edges.clear();
        for (id, (polyline, corridor)) in routed {
            if cheap {
                self.cheap_edges.push(id);
            }
            let same = self.edges.get(&id).is_some_and(|edge| {
                Arc::ptr_eq(&edge.polyline, &polyline)
                    || edge.polyline.as_ref() == polyline.as_ref()
            });
            if same {
                if let Some(edge) = self.edges.get_mut(&id) {
                    edge.corridor = corridor;
                    edge.cheap = cheap;
                }
                self.routes.insert(id, polyline);
            } else {
                self.routes.insert(id, Arc::clone(&polyline));
                self.place_edge(id, polyline, corridor, cheap);
            }
        }
    }

    // ---- placement ----------------------------------------------------------

    fn place(&mut self, owner: HitOwner, kind: RegionKind, bounds: Rect, z: i32) -> RegionHandle {
        self.stats.index_inserts += 1;
        self.index.insert_with_z(owner, kind, bounds, z)
    }

    fn remove(&mut self, handle: RegionHandle) {
        if self.index.remove(handle) {
            self.stats.index_removes += 1;
        }
    }

    fn place_single(&mut self, owner: HitOwner, kind: RegionKind, bounds: Rect, z: i32) -> Placed {
        Placed {
            handle: self.place(owner, kind, bounds, z),
            bounds,
            z,
        }
    }

    fn place_card(
        &mut self,
        id: EntityId,
        rect: Rect,
        collapsed: bool,
        columns: &[ColumnId],
        z: i32,
        draw_index: usize,
    ) {
        self.unplace_card(id);
        let card = self.place_single(HitOwner::Entity(id), RegionKind::Card, rect, z);
        let mut ports: Vec<(PortKey, Placed)> =
            Vec::with_capacity(if collapsed { 2 } else { columns.len() * 2 });
        if collapsed {
            let half_w = PX_CARD_ANCHOR_HALF_WIDTH;
            let half_h = rect.size.h / 2;
            let middle = rect.origin.y + half_h;
            for side in [Side::Left, Side::Right] {
                let x = port_position(rect, middle, side).x;
                let bounds = Rect::new(
                    Point::new(x - half_w, middle - half_h),
                    Size::new(half_w + half_w, half_h + half_h),
                );
                let placed =
                    self.place_single(HitOwner::CardPort(id, side), RegionKind::Port, bounds, z);
                ports.push((PortKey { column: None, side }, placed));
            }
        } else {
            let half = PX_PORT_HALF_WIDTH;
            let row_half = PX_ROW_HALF;
            for (ordinal, column) in columns.iter().enumerate() {
                let row_y = row_center_y(rect, ordinal);
                for side in [Side::Left, Side::Right] {
                    let x = port_position(rect, row_y, side).x;
                    let bounds = Rect::new(
                        Point::new(x - half, row_y - row_half),
                        Size::new(half + half, row_half + row_half),
                    );
                    let placed =
                        self.place_single(HitOwner::Port(id, *column), RegionKind::Port, bounds, z);
                    ports.push((
                        PortKey {
                            column: Some(*column),
                            side,
                        },
                        placed,
                    ));
                }
            }
        }
        self.cards.insert(
            id,
            PlacedCard {
                card: Some(card),
                ports,
                z,
                draw_index,
                collapsed,
                columns: columns.to_vec(),
            },
        );
    }

    fn unplace_card(&mut self, id: EntityId) {
        if let Some(card) = self.cards.remove(&id) {
            if let Some(placed) = card.card {
                self.remove(placed.handle);
            }
            for (_, placed) in card.ports {
                self.remove(placed.handle);
            }
        }
    }

    fn place_edge(
        &mut self,
        id: RelationshipId,
        polyline: Arc<[Point]>,
        corridor: Rect,
        cheap: bool,
    ) {
        if let Some(old) = self.edges.remove(&id) {
            for handle in old.segments {
                self.remove(handle);
            }
        }
        let mut segments = Vec::with_capacity(polyline.len().saturating_sub(1));
        for segment in polyline.windows(2) {
            if segment[0] == segment[1] {
                continue;
            }
            let bounds = Rect::spanning_segment(segment[0], segment[1], PX_EDGE_HIT_HALF);
            segments.push(self.place(
                HitOwner::Relationship(id),
                RegionKind::EdgeSegment,
                bounds,
                0,
            ));
        }
        self.edges.insert(
            id,
            PlacedEdge {
                polyline,
                segments,
                corridor,
                cheap,
            },
        );
    }

    fn refresh_handles(&mut self) {
        if self.handle_ids.is_empty() && self.handles.is_empty() {
            return;
        }
        let mut desired: Vec<(HandleId, Rect)> = Vec::with_capacity(self.handle_ids.len());
        for id in &self.handle_ids {
            if let Some(anchor) = self.handle_anchor(id) {
                desired.push((*id, centered_handle(anchor)));
            }
        }
        let unchanged = desired.len() == self.handles.len()
            && desired.iter().zip(self.handles.iter()).all(
                |((id, bounds), (placed_id, placed))| id == placed_id && *bounds == placed.bounds,
            );
        if unchanged {
            return;
        }
        let old_handles = std::mem::take(&mut self.handles);
        for (_, placed) in old_handles {
            self.remove(placed.handle);
        }
        for (id, bounds) in desired {
            let placed =
                self.place_single(HitOwner::Handle(id), RegionKind::Port, bounds, HANDLE_Z);
            self.handles.push((id, placed));
        }
    }

    fn handle_anchor(&self, handle: &HandleId) -> Option<Point> {
        match *handle {
            HandleId::Resize { target, handle } => {
                let rect = match target {
                    ResizeTarget::Entity(entity) => self.card_rects.get(&entity)?,
                    ResizeTarget::Note(note) => self.note_rects.get(&note)?,
                    ResizeTarget::Area(area) => self.area_rects.get(&area)?,
                };
                Some(resize_anchor(*rect, handle))
            }
            HandleId::Waypoint {
                relationship,
                index,
            } => self.effective_waypoints(relationship).get(index).copied(),
            HandleId::WaypointInsert {
                relationship,
                segment,
            } => {
                let route = self.routes.get(&relationship)?;
                let a = route.get(segment)?;
                let b = route.get(segment + 1)?;
                Some(Point::new(
                    Fixed::from_raw((a.x.raw() + b.x.raw()).div_euclid(2)),
                    Fixed::from_raw((a.y.raw() + b.y.raw()).div_euclid(2)),
                ))
            }
        }
    }

    fn mark_nearby_dirty(&self, rect: Rect, dirty: &mut BTreeSet<RelationshipId>) {
        let inflated = rect.inflate(PX_ROUTE_INFLUENCE);
        for region in self
            .index
            .query_kind_rect_iter(RegionKind::EdgeSegment, inflated)
        {
            if let HitOwner::Relationship(id) = region.owner
                && region.bounds.intersects(inflated)
            {
                dirty.insert(id);
            }
        }
    }

    // ---- routing ------------------------------------------------------------

    /// Routes a single drawable relationship, serving from the route cache on
    /// an exact key match.
    #[allow(clippy::too_many_arguments)]
    fn route_one(
        &mut self,
        id: RelationshipId,
        relationship: &Relationship,
        diagram: &Diagram,
        previews: &DragPreview,
        cheap: bool,
        obs_pairs: &mut Vec<(EntityId, Rect)>,
        obs_rects: &mut Vec<Rect>,
    ) -> Option<(Arc<[Point]>, Rect)> {
        let source_rect = self.card_rects.get(&relationship.source_entity).copied()?;
        let target_rect = self.card_rects.get(&relationship.target_entity).copied()?;
        let bundle = self.bundles.get(&id).copied().unwrap_or((0, 1));
        let rank = bundle.0 as usize;
        let total = bundle.1 as usize;
        let self_loop = relationship.source_entity == relationship.target_entity;

        let waypoints: &[Point] = previews
            .waypoints
            .get(&id)
            .or_else(|| self.waypoints.get(&id))
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let (start, end) = if self_loop {
            (
                Port {
                    position: source_rect.origin,
                    side: Side::Top,
                },
                Port {
                    position: source_rect.origin,
                    side: Side::Top,
                },
            )
        } else {
            edge_ports(relationship, diagram, source_rect, target_rect)
        };
        let corridor = if self_loop {
            obs_rects.clear();
            Rect::default()
        } else {
            route_obstacles_rtree(&self.index, relationship, start, end, obs_pairs, obs_rects)
        };
        let key = RouteKey {
            relationship: id,
            start: port_key(start),
            end: port_key(end),
            waypoints: hash_points(waypoints),
            obstacles: hash_rects(obs_rects),
            bundle,
            cheap,
        };

        let cache_map = if cheap {
            &mut self.cheap_route_cache
        } else {
            &mut self.route_cache
        };
        let polyline = if let Some(cached) = cache_map.get(&key) {
            self.stats.route_cache_hits += 1;
            Arc::clone(cached)
        } else {
            self.stats.routes_computed += 1;
            let shaped = if self_loop {
                route::self_loop_with_lane(source_rect, rank)
            } else {
                let options = RouteOptions {
                    max_expansions: if cheap { 2_000 } else { 20_000 },
                    ..RouteOptions::default()
                };
                let base = route::route(start, end, waypoints, obs_rects, &options);
                if bundle.1 > 1 {
                    route::parallel_edge(&base, rank, total, PX_PARALLEL_EDGE_SPACING)
                } else {
                    base
                }
            };
            let arc: Arc<[Point]> = Arc::from(shaped);
            let cache_map = if cheap {
                &mut self.cheap_route_cache
            } else {
                &mut self.route_cache
            };
            if cache_map.len() > 8_192 {
                cache_map.clear();
            }
            cache_map.insert(key, Arc::clone(&arc));
            arc
        };
        Some((polyline, corridor))
    }

    /// Routes every drawable relationship (cold rebuild or topology change).
    fn routes_for_all(
        &mut self,
        diagram: &Diagram,
        previews: &DragPreview,
        cheap: bool,
    ) -> BTreeMap<RelationshipId, (Arc<[Point]>, Rect)> {
        let mut routes: BTreeMap<RelationshipId, (Arc<[Point]>, Rect)> = BTreeMap::new();
        let mut obs_pairs: Vec<(EntityId, Rect)> = Vec::new();
        let mut obs_rects: Vec<Rect> = Vec::new();
        for (&id, relationship) in &diagram.relationships {
            if !self.relationship_drawable(&id, relationship) {
                continue;
            }
            if let Some(routed) = self.route_one(
                id,
                relationship,
                diagram,
                previews,
                cheap,
                &mut obs_pairs,
                &mut obs_rects,
            ) {
                routes.insert(id, routed);
            }
        }
        routes
    }

    /// Mutates ONLY the relationships in `dirty` inside `self.routes` and
    /// `self.edges`, leaving every unaffected edge untouched (zero clones,
    /// zero `BTreeMap` rebuild).
    fn update_dirty_routes(
        &mut self,
        diagram: &Diagram,
        previews: &DragPreview,
        dirty: &BTreeSet<RelationshipId>,
        cheap: bool,
    ) {
        if dirty.is_empty() {
            return;
        }
        let mut obs_pairs: Vec<(EntityId, Rect)> = Vec::new();
        let mut obs_rects: Vec<Rect> = Vec::new();
        for &id in dirty {
            let Some(relationship) = diagram.relationships.get(&id) else {
                continue;
            };
            if !self.relationship_drawable(&id, relationship) {
                continue;
            }
            let Some((polyline, corridor)) = self.route_one(
                id,
                relationship,
                diagram,
                previews,
                cheap,
                &mut obs_pairs,
                &mut obs_rects,
            ) else {
                continue;
            };
            if cheap {
                self.cheap_edges.push(id);
            }
            let same = self.edges.get(&id).is_some_and(|edge| {
                Arc::ptr_eq(&edge.polyline, &polyline)
                    || edge.polyline.as_ref() == polyline.as_ref()
            });
            if same {
                if let Some(edge) = self.edges.get_mut(&id) {
                    edge.corridor = corridor;
                    edge.cheap = cheap;
                }
                self.routes.insert(id, polyline);
            } else {
                self.routes.insert(id, Arc::clone(&polyline));
                self.place_edge(id, polyline, corridor, cheap);
            }
        }
    }
}

/// Half-width of a collapsed card's side-anchor hit region, logical px.
const CARD_ANCHOR_HALF_WIDTH: f64 = 6.0;

#[inline]
fn px(value: f64) -> Fixed {
    Fixed::from_f64(value).unwrap_or(Fixed::ZERO)
}

#[inline]
fn centered_handle(center: Point) -> Rect {
    Rect::from_corners(
        center.translate(-PX_HANDLE_HALF, -PX_HANDLE_HALF),
        center.translate(PX_HANDLE_HALF, PX_HANDLE_HALF),
    )
}

#[inline]
fn port_position(rect: Rect, y: Fixed, side: Side) -> Point {
    match side {
        Side::Left => Point::new(rect.min_x(), y),
        Side::Right => Point::new(rect.max_x(), y),
        Side::Top => Point::new(rect.origin.x + rect.size.w / 2, rect.min_y()),
        Side::Bottom => Point::new(rect.origin.x + rect.size.w / 2, rect.max_y()),
    }
}

#[inline]
fn row_center_y(rect: Rect, ordinal: usize) -> Fixed {
    let offset = (ordinal as i64)
        .saturating_mul(ROW_STEP_RAW)
        .saturating_add(ROW_BASE_OFFSET_RAW);
    Fixed::from_raw(rect.origin.y.raw().saturating_add(offset))
}

#[inline]
fn sanitize_size(size: Size) -> Size {
    Size::new(
        if size.w > Fixed::ZERO {
            size.w
        } else {
            PX_DEFAULT_CARD_WIDTH
        },
        if size.h > Fixed::ZERO {
            size.h
        } else {
            PX_HEADER_HEIGHT
        },
    )
}

#[inline]
fn entity_has_comment(entity: &Entity) -> bool {
    entity
        .comment
        .as_deref()
        .is_some_and(|comment| !comment.trim().is_empty())
}

#[inline]
fn column_has_comment(column: &Column) -> bool {
    column
        .comment
        .as_deref()
        .is_some_and(|comment| !comment.trim().is_empty())
}

#[inline]
fn bundle_key(a: EntityId, b: EntityId) -> (EntityId, EntityId) {
    if a <= b { (a, b) } else { (b, a) }
}

#[inline]
fn port_key(port: Port) -> [i64; 3] {
    [
        port.position.x.raw(),
        port.position.y.raw(),
        port.side as i64,
    ]
}

/// FNV-style word hash over point raw coordinates (order-sensitive).
#[inline]
fn hash_points(points: &[Point]) -> u64 {
    let mut hash = Hasher::new();
    hash.write_usize(points.len());
    for point in points {
        hash.write_point(*point);
    }
    hash.finish()
}

#[inline]
fn hash_rects(rects: &[Rect]) -> u64 {
    let mut hash = Hasher::new();
    hash.write_usize(rects.len());
    for rect in rects {
        hash.write_rect(*rect);
    }
    hash.finish()
}

/// Precomputed per-column badge bitmasks for one entity (`BADGE_PK | BADGE_FK | BADGE_UNIQUE`),
/// stored inline on the stack for entities with `<= 64` columns (zero heap allocation).
enum EntityBadgeMasks {
    Inline([u8; 64]),
    Heap(Vec<u8>),
}

impl EntityBadgeMasks {
    fn compute(entity: &Entity, fk_cols: &[ColumnId]) -> Self {
        let len = entity.columns.len();
        let mut storage = if len <= 64 {
            EntityBadgeMasks::Inline([0u8; 64])
        } else {
            EntityBadgeMasks::Heap(vec![0u8; len])
        };
        let slice = storage.as_mut_slice(len);

        if entity.constraints.is_empty() && entity.indexes.is_empty() && fk_cols.is_empty() {
            return storage;
        }

        if len <= 32 {
            for constraint in entity.constraints.values() {
                let bit = match constraint.kind {
                    ConstraintKind::PrimaryKey => BADGE_PK,
                    ConstraintKind::ForeignKey { .. } => BADGE_FK,
                    ConstraintKind::Unique => BADGE_UNIQUE,
                    ConstraintKind::Check => continue,
                };
                for cid in &constraint.columns {
                    if let Some(pos) = entity.columns.iter().position(|c| c == cid) {
                        slice[pos] |= bit;
                    }
                }
            }
            for index in entity.indexes.values() {
                if index.unique
                    && index.keys.len() == 1
                    && let Some(cid) = index.keys[0].column
                    && let Some(pos) = entity.columns.iter().position(|c| *c == cid)
                {
                    slice[pos] |= BADGE_UNIQUE;
                }
            }
            for cid in fk_cols {
                if let Some(pos) = entity.columns.iter().position(|c| c == cid) {
                    slice[pos] |= BADGE_FK;
                }
            }
        } else {
            let mut col_pos: HashMap<ColumnId, usize> = HashMap::with_capacity(len);
            for (pos, &cid) in entity.columns.iter().enumerate() {
                col_pos.insert(cid, pos);
            }
            for constraint in entity.constraints.values() {
                let bit = match constraint.kind {
                    ConstraintKind::PrimaryKey => BADGE_PK,
                    ConstraintKind::ForeignKey { .. } => BADGE_FK,
                    ConstraintKind::Unique => BADGE_UNIQUE,
                    ConstraintKind::Check => continue,
                };
                for cid in &constraint.columns {
                    if let Some(&pos) = col_pos.get(cid) {
                        slice[pos] |= bit;
                    }
                }
            }
            for index in entity.indexes.values() {
                if index.unique
                    && index.keys.len() == 1
                    && let Some(cid) = index.keys[0].column
                    && let Some(&pos) = col_pos.get(&cid)
                {
                    slice[pos] |= BADGE_UNIQUE;
                }
            }
            for cid in fk_cols {
                if let Some(&pos) = col_pos.get(cid) {
                    slice[pos] |= BADGE_FK;
                }
            }
        }

        storage
    }

    #[inline]
    fn as_mut_slice(&mut self, len: usize) -> &mut [u8] {
        match self {
            EntityBadgeMasks::Inline(buf) => &mut buf[..len],
            EntityBadgeMasks::Heap(vec) => vec.as_mut_slice(),
        }
    }

    #[inline]
    fn get(&self, idx: usize, nullable: bool) -> u8 {
        let base = match self {
            EntityBadgeMasks::Inline(buf) => buf[idx],
            EntityBadgeMasks::Heap(vec) => vec[idx],
        };
        base | if nullable { BADGE_NULLABLE } else { 0 }
    }
}

/// Hashes everything about an entity that its measured size depends on.
fn hash_entity(
    hash: &mut Hasher,
    schema_name: Option<&str>,
    entity: &Entity,
    fk_cols: &[ColumnId],
) {
    hash.write_id(&entity.id.as_uuid());
    hash.write_id(&entity.schema.as_uuid());
    hash.write_u8(entity.kind as u8);
    hash.write_str(&entity.name);
    hash.write_bool(entity_has_comment(entity));
    match schema_name {
        Some(name) => {
            hash.write_bool(true);
            hash.write_str(name);
        }
        None => hash.write_bool(false),
    }
    hash.write_usize(entity.columns.len());
    let badge_masks = EntityBadgeMasks::compute(entity, fk_cols);
    let mut data_iter = entity.column_data.iter();
    let mut in_order = true;
    for (idx, column_id) in entity.columns.iter().enumerate() {
        hash.write_id(&column_id.as_uuid());
        let column = if in_order {
            match data_iter.next() {
                Some((k, v)) if k == column_id => Some(v),
                _ => {
                    in_order = false;
                    entity.column_data.get(column_id)
                }
            }
        } else {
            entity.column_data.get(column_id)
        };
        match column {
            Some(column) => {
                hash.write_str(&column.name);
                hash.write_str(&column.normalized_type);
                hash.write_bool(column_has_comment(column));
                let mask = badge_masks.get(idx, column.nullable);
                hash.write_usize(mask.count_ones() as usize);
            }
            None => hash.write_u8(0),
        }
    }
}

fn hash_non_doc_filters(hash: &mut Hasher, filters: &ViewFilters, options: &VisibilityOptions) {
    for id in &filters.hidden_schemas {
        hash.write_id(&id.as_uuid());
    }
    for id in &filters.hidden_areas {
        hash.write_id(&id.as_uuid());
    }
    for id in &filters.hidden_entities {
        hash.write_id(&id.as_uuid());
    }
    hash.write_bool(filters.hide_relationships);

    for kind in &options.kinds {
        hash.write_u8(*kind as u8);
    }
    match &options.neighborhood {
        Some(neighborhood) => {
            hash.write_bool(true);
            hash.write_usize(neighborhood.seeds.len());
            for seed in &neighborhood.seeds {
                hash.write_id(&seed.as_uuid());
            }
            hash.write_bool(neighborhood.depth.is_some());
            hash.write_u64(u64::from(neighborhood.depth.unwrap_or(0)));
        }
        None => hash.write_bool(false),
    }
    hash.write_usize(options.locked.len());
    for id in &options.locked {
        hash.write_id(&id.as_uuid());
    }
}

fn non_document_fingerprint(
    measurer_epoch: u64,
    filters: &ViewFilters,
    options: &VisibilityOptions,
) -> u64 {
    let mut hash = Hasher::new();
    hash.write_u64(measurer_epoch);
    hash_non_doc_filters(&mut hash, filters, options);
    hash.finish()
}

/// The ports an edge leaves and enters: each on the side of its card facing
/// the other card (dominant axis of the center delta), vertically at the
/// paired column's row (or the header center when the card is collapsed, the
/// edge has no pairs or the column is unknown).
fn edge_ports(
    relationship: &Relationship,
    diagram: &Diagram,
    source_rect: Rect,
    target_rect: Rect,
) -> (Port, Port) {
    let dx = (target_rect.center().x - source_rect.center().x).raw() as f64;
    let dy = (target_rect.center().y - source_rect.center().y).raw() as f64;
    let horizontal = dx.abs() >= dy.abs();
    let source_side = if horizontal {
        if dx >= 0.0 { Side::Right } else { Side::Left }
    } else if dy >= 0.0 {
        Side::Bottom
    } else {
        Side::Top
    };
    let target_side = match source_side {
        Side::Right => Side::Left,
        Side::Left => Side::Right,
        Side::Bottom => Side::Top,
        Side::Top => Side::Bottom,
    };
    (
        port_on_side(relationship, diagram, source_rect, true, source_side),
        port_on_side(relationship, diagram, target_rect, false, target_side),
    )
}

/// The port for one edge end on `rect`: the side's edge, at the paired
/// column's row center (first pair for the source, its counterpart for the
/// target), or the header center when there are no pairs, the column is
/// unknown or the card is collapsed.
fn port_on_side(
    relationship: &Relationship,
    diagram: &Diagram,
    rect: Rect,
    source_end: bool,
    side: Side,
) -> Port {
    let entity_id = if source_end {
        relationship.source_entity
    } else {
        relationship.target_entity
    };
    let paired: Option<ColumnId> = relationship
        .column_pairs
        .first()
        .map(|pair| if source_end { pair.0 } else { pair.1 });
    let row_y = if is_collapsed(diagram, entity_id) {
        None
    } else {
        paired.and_then(|column| {
            let entity = diagram.entities.get(&entity_id)?;
            let ordinal = entity.columns.iter().position(|c| *c == column)?;
            Some(row_center_y(rect, ordinal))
        })
    };
    let y = row_y.unwrap_or_else(|| rect.origin.y + PX_HEADER_HALF);
    Port {
        position: port_position(rect, y, side),
        side,
    }
}

/// Obstacles for one route: every other card rect intersecting the router's
/// own search corridor around the endpoint stubs, queried via the partitioned
/// `RegionKind::Card` R-tree and sorted by `EntityId` so `obstacles` and
/// `RouteKey::obstacles` stay 100% bit-identical to scanning `card_rects`.
fn route_obstacles_rtree(
    index: &SpatialIndex<HitOwner>,
    relationship: &Relationship,
    start: Port,
    end: Port,
    obs_pairs: &mut Vec<(EntityId, Rect)>,
    obs_rects: &mut Vec<Rect>,
) -> Rect {
    const SLACK: Fixed = Fixed::from_raw((16 + 512) * UNITS_PER_PIXEL);
    let stub = |port: Port| {
        Point::new(
            port.position.x
                + Fixed::from_raw(Side::unit(port.side).0.saturating_mul(16 * UNITS_PER_PIXEL)),
            port.position.y
                + Fixed::from_raw(Side::unit(port.side).1.saturating_mul(16 * UNITS_PER_PIXEL)),
        )
    };
    let corridor = Rect::from_corners(stub(start), stub(end)).inflate(SLACK);
    obs_pairs.clear();
    for region in index.query_kind_rect_iter(RegionKind::Card, corridor) {
        if let HitOwner::Entity(id) = region.owner
            && id != relationship.source_entity
            && id != relationship.target_entity
            && region.bounds.intersects(corridor)
        {
            obs_pairs.push((id, region.bounds));
        }
    }
    obs_pairs.sort_unstable_by_key(|(id, _)| *id);
    obs_rects.clear();
    obs_rects.extend(obs_pairs.iter().map(|&(_, rect)| rect));
    corridor
}

/// Builds the frame's [`DrawList`] for `diagram` as seen through `camera`,
/// with default scene options.
///
/// Deterministic: identical inputs produce identical lists (see the tests).
/// The list is viewport-space; `viewport` is its size in logical pixels.
pub fn build_scene(
    diagram: &Diagram,
    camera: &Camera,
    viewport: Size,
    view: SceneView,
    cache: &mut SceneCache,
) -> DrawList {
    build_scene_with_options(
        diagram,
        camera,
        viewport,
        view,
        &SceneOptions::default(),
        cache,
    )
}

/// [`build_scene_with_options`] with an explicit monotonic document
/// `generation` hint so repeated frames on an unchanged document skip full
/// content fingerprinting in O(1).
pub fn build_scene_with_generation(
    diagram: &Diagram,
    generation: u64,
    camera: &Camera,
    viewport: Size,
    view: SceneView,
    options: &SceneOptions<'_>,
    cache: &mut SceneCache,
) -> DrawList {
    cache.set_doc_generation(diagram.id, generation);
    build_scene_with_options(diagram, camera, viewport, view, options, cache)
}

/// [`build_scene`] with the scene-side options: visibility, selected areas and
/// notes, in-flight previews, handles, snap guides and remote overlays.
pub fn build_scene_with_options(
    diagram: &Diagram,
    camera: &Camera,
    viewport: Size,
    view: SceneView,
    options: &SceneOptions<'_>,
    cache: &mut SceneCache,
) -> DrawList {
    let previews: Cow<'_, DragPreview> = if view.drag_positions.is_empty()
        || (view.drag_positions.len() == options.preview.positions.len()
            && view
                .drag_positions
                .iter()
                .eq(options.preview.positions.iter()))
    {
        Cow::Borrowed(options.preview)
    } else {
        let mut merged = options.preview.clone();
        merged
            .positions
            .extend(view.drag_positions.iter().map(|(id, point)| (*id, *point)));
        Cow::Owned(merged)
    };
    cache.sync_scene(diagram, view.filters, options.visibility, previews.as_ref());

    let visible = visible_rect(camera, viewport);
    let zoom = camera.zoom;
    let at = |p: Point| {
        let s = camera.world_to_screen(p);
        (s.x, s.y)
    };
    let screen_rect = |rect: Rect| {
        let (x, y) = at(rect.origin);
        let (x2, y2) = at(Point::new(rect.max_x(), rect.max_y()));
        ScreenRect::new(x, y, x2 - x, y2 - y)
    };
    let on_screen = |rect: Rect| rect.intersects(visible);
    let dragging_entity = |entity: &EntityId| -> bool {
        previews.positions.contains_key(entity) || previews.sizes.contains_key(entity)
    };

    let selected = SelectionLookup::from_slice(view.selection);
    let selected_relationships = SelectionLookup::from_slice(view.selected_relationships);
    let selected_areas = SelectionLookup::from_slice(options.selected_areas);
    let selected_notes = SelectionLookup::from_slice(options.selected_notes);

    // Columns on a selected or hovered relationship draw highlighted.
    let mut highlighted: FastSet<(EntityId, ColumnId)> = FastSet::default();
    let mut highlight_relationship = |id: RelationshipId| {
        if let Some(relationship) = diagram.relationships.get(&id) {
            for (source, target) in &relationship.column_pairs {
                highlighted.insert((relationship.source_entity, *source));
                highlighted.insert((relationship.target_entity, *target));
            }
        }
    };
    for &id in view.selected_relationships {
        highlight_relationship(id);
    }
    if let Some(HitOwner::Relationship(id)) = view.hover {
        highlight_relationship(id);
    }

    let mut list = DrawList {
        viewport: (viewport.w.to_f64(), viewport.h.to_f64()),
        background: BackgroundDraw {
            fill: BackgroundDraw::default().fill,
            grid: grid_for(camera, viewport),
        },
        ..DrawList::default()
    };

    // Fast path for overview zoom: when `visible` strictly encloses the cached
    // `content_bounds`, every non-empty visible item is on screen, so we can
    // walk the already-sorted structures directly without R-tree traversal or
    // re-sorting. Otherwise use the partitioned R-trees for O(log N + K) culling.
    let all_on_screen = !visible.is_empty()
        && cache.content_bounds().is_some_and(|cb| {
            visible.min_x() <= cb.min_x()
                && visible.max_x() >= cb.max_x()
                && visible.min_y() <= cb.min_y()
                && visible.max_y() >= cb.max_y()
        });

    let mut visible_areas: Vec<(i32, AreaId, Rect)> = Vec::new();
    let mut visible_cards: Vec<(usize, EntityId, Rect)> = Vec::new();
    let mut visible_notes: Vec<(NoteId, Rect)> = Vec::new();
    let mut visible_edges: Vec<RelationshipId> = Vec::new();

    if all_on_screen {
        visible_areas.reserve(cache.area_rects.len());
        for (&id, &rect) in &cache.area_rects {
            if !rect.is_empty() {
                let depth = cache.area_depths.get(&id).copied().unwrap_or(0);
                visible_areas.push((depth, id, rect));
            }
        }
        visible_areas.sort_unstable_by_key(|&(depth, id, _)| (depth, id));

        visible_cards.reserve(cache.card_rects.len());
        for (draw_index, &id) in cache.draw_order_ids.iter().enumerate() {
            if let Some(&rect) = cache.card_rects.get(&id)
                && !rect.is_empty()
            {
                visible_cards.push((draw_index, id, rect));
            }
        }

        visible_notes.reserve(cache.note_rects.len());
        for (&id, &rect) in &cache.note_rects {
            if !rect.is_empty() {
                visible_notes.push((id, rect));
            }
        }
    } else if !visible.is_empty() {
        for region in cache.index.query_kind_rect_iter(RegionKind::Card, visible) {
            if !region.bounds.intersects(visible) {
                continue;
            }
            match region.owner {
                HitOwner::Area(id) => {
                    let depth = cache.area_depths.get(&id).copied().unwrap_or(0);
                    visible_areas.push((depth, id, region.bounds));
                }
                HitOwner::Entity(id) => {
                    let draw_index = cache.cards.get(&id).map_or(0, |c| c.draw_index);
                    visible_cards.push((draw_index, id, region.bounds));
                }
                HitOwner::Note(id) => {
                    visible_notes.push((id, region.bounds));
                }
                _ => {}
            }
        }
        visible_areas.sort_unstable_by_key(|&(depth, id, _)| (depth, id));
        visible_cards.sort_unstable_by_key(|&(draw_index, _, _)| draw_index);
        visible_notes.sort_unstable_by_key(|&(id, _)| id);

        for region in cache
            .index
            .query_kind_rect_iter(RegionKind::EdgeSegment, visible)
        {
            if let HitOwner::Relationship(id) = region.owner
                && region.bounds.intersects(visible)
            {
                visible_edges.push(id);
            }
        }
        visible_edges.sort_unstable();
        visible_edges.dedup();
    }

    // Areas, back to front: shallower areas first, then area id order.
    list.areas.reserve(visible_areas.len());
    for (_, area_id, world_rect) in &visible_areas {
        let Some(area) = diagram.areas.get(area_id) else {
            continue;
        };
        let rect = screen_rect(*world_rect);
        list.areas.push(AreaDraw {
            area: area.id,
            rect,
            fill: area.color,
            border: area.color,
            label: TextRun::new(area.name.clone(), rect.w.max(0.0), 12.0 * zoom),
            collapsed: area.collapsed,
            selected: selected_areas.contains(&area.id),
            hovered: view.hover == Some(HitOwner::Area(area.id)),
            dragging: previews.areas.contains_key(&area.id),
        });
    }

    // Edges, in deterministic RelationshipId order.
    let show_edge_labels = zoom >= EDGE_LABELS_MIN_ZOOM;
    let push_edge = |id: RelationshipId, polyline: &[Point], out: &mut Vec<EdgeDraw>| {
        let Some(relationship) = diagram.relationships.get(&id) else {
            return;
        };
        let mut points = Vec::with_capacity(polyline.len());
        for &p in polyline {
            points.push(at(p));
        }
        let kind = match relationship.kind {
            RelationshipKind::ForeignKey => EdgeKind::ForeignKey,
            RelationshipKind::Dependency => EdgeKind::Dependency,
            RelationshipKind::Logical => EdgeKind::Logical,
        };
        let (start_cardinality, end_cardinality) = if show_edge_labels {
            let (start_label, end_label) = relationship_labels(diagram, relationship);
            (
                Some(TextRun::new(
                    start_label.to_owned(),
                    30.0 * zoom,
                    11.0 * zoom,
                )),
                Some(TextRun::new(end_label.to_owned(), 30.0 * zoom, 11.0 * zoom)),
            )
        } else {
            (None, None)
        };
        out.push(EdgeDraw {
            relationship: id,
            polyline: points,
            color: EDGE_COLOR,
            width: 1.5,
            kind,
            selected: selected_relationships.contains(&id),
            hovered: view.hover == Some(HitOwner::Relationship(id)),
            arrow_end: relationship.kind == RelationshipKind::ForeignKey,
            start_cardinality,
            end_cardinality,
        });
    };
    if all_on_screen {
        list.edges.reserve(cache.routes.len());
        for (&id, polyline) in &cache.routes {
            if polyline.len() >= 2 {
                push_edge(id, polyline, &mut list.edges);
            }
        }
    } else {
        list.edges.reserve(visible_edges.len());
        for id in visible_edges {
            if let Some(polyline) = cache.routes.get(&id) {
                push_edge(id, polyline, &mut list.edges);
            }
        }
    }

    // Cards, in the layout's documented z-order: listed entities back to
    // front, then the unlisted ones in map order.
    let show_rows = zoom >= CARD_ROWS_MIN_ZOOM;
    let show_badges = zoom >= BADGES_MIN_ZOOM;
    let has_entity_colors = !diagram.layout.entity_colors.is_empty();
    let has_highlighted = !highlighted.is_empty();
    list.cards.reserve(visible_cards.len());
    for &(_, entity_id, world_rect) in &visible_cards {
        let Some(entity) = diagram.entities.get(&entity_id) else {
            continue;
        };
        let frame = screen_rect(world_rect);
        let collapsed = cache
            .cards
            .get(&entity_id)
            .is_some_and(|card| card.collapsed);
        let header = ScreenRect::new(
            frame.x,
            frame.y,
            frame.w,
            (HEADER_HEIGHT * zoom).min(frame.h),
        );
        let mut rows = if !collapsed && show_rows {
            Vec::with_capacity(entity.columns.len())
        } else {
            Vec::new()
        };
        if !collapsed && show_rows {
            let badge_masks = if show_badges {
                let fk_cols = cache
                    .fk_sources_by_entity
                    .get(&entity_id)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                Some(EntityBadgeMasks::compute(entity, fk_cols))
            } else {
                None
            };
            let badge_px = ((BADGE_SLOT - BADGE_TAIL) * zoom).max(0.0);
            let row_h_px = ROW_HEIGHT * zoom;
            let row_base_y = frame.y + (HEADER_HEIGHT + CARD_PADDING) * zoom;
            let badge_y_offset = (row_h_px - badge_px) / 2.0;
            let name_font = NAME_FONT_SIZE * zoom;
            let type_font = TYPE_FONT_SIZE * zoom;
            let pad_px = CARD_PADDING * zoom;

            for (ordinal, column_id) in entity.columns.iter().enumerate() {
                let Some(column) = entity.column_data.get(column_id) else {
                    continue;
                };
                let y = row_base_y + ordinal as f64 * row_h_px;
                let row = ScreenRect::new(frame.x, y, frame.w, row_h_px);
                let badges: Vec<(Badge, ScreenRect)> = if let Some(masks) = &badge_masks {
                    let mask = masks.get(ordinal, column.nullable);
                    let count = mask.count_ones() as usize;
                    if count == 0 {
                        Vec::new()
                    } else {
                        let mut v = Vec::with_capacity(count);
                        let mut i = 0usize;
                        for (bit, badge) in [
                            (BADGE_PK, Badge::PrimaryKey),
                            (BADGE_FK, Badge::ForeignKey),
                            (BADGE_UNIQUE, Badge::Unique),
                            (BADGE_NULLABLE, Badge::Nullable),
                        ] {
                            if (mask & bit) != 0 {
                                let x = frame.x + (CARD_PADDING + i as f64 * BADGE_SLOT) * zoom;
                                v.push((
                                    badge,
                                    ScreenRect::new(x, y + badge_y_offset, badge_px, badge_px),
                                ));
                                i += 1;
                            }
                        }
                        v
                    }
                } else {
                    Vec::new()
                };
                // Below the badge LOD the glyphs are gone, so the text starts
                // where a badgeless row does.
                let text_inset = if badges.is_empty() {
                    CARD_PADDING
                } else {
                    CARD_PADDING + badges.len() as f64 * BADGE_SLOT + BADGE_TAIL
                };
                let text_x = frame.x + text_inset * zoom;
                let max_width = (frame.x + frame.w - text_x - pad_px).max(0.0);
                let has_comment = column_has_comment(column);
                let type_room = if has_comment {
                    COMMENT_SLOT * zoom
                } else {
                    0.0
                };
                let gap_px = (NAME_TYPE_GAP * 0.5) * zoom;
                let avail = (max_width - type_room - gap_px).max(0.0);
                let name_need = FALLBACK_MEASURER.measure(&column.name, name_font) * 1.15;
                let type_need =
                    FALLBACK_MEASURER.measure(&column.normalized_type, type_font) * 1.15;
                let (name_max, type_max) = if name_need + type_need <= avail {
                    // Both fit comfortably: give each generous room so real fonts
                    // never clip unnecessarily.
                    let slack = avail - name_need - type_need;
                    (name_need + slack * 0.5, type_need + slack * 0.5)
                } else if name_need + type_need > 0.0 {
                    let ratio = (name_need / (name_need + type_need)).clamp(0.32, 0.68);
                    (avail * ratio, avail * (1.0 - ratio))
                } else {
                    (avail * 0.5, avail * 0.5)
                };
                rows.push(ColumnRowDraw {
                    rect: row,
                    name: TextRun::new(column.name.clone(), name_max, name_font),
                    type_text: TextRun::new(column.normalized_type.clone(), type_max, type_font),
                    badges,
                    highlighted: has_highlighted && highlighted.contains(&(entity_id, column.id)),
                    has_comment,
                });
            }
        }
        list.cards.push(CardDraw {
            entity: entity_id,
            kind: entity.kind,
            frame,
            header,
            title: TextRun::new(
                entity.name.clone(),
                (frame.w - 2.0 * CARD_PADDING * zoom).max(0.0),
                TITLE_FONT_SIZE * zoom,
            ),
            schema: diagram.schemas.get(&entity.schema).map(|schema| {
                TextRun::new(
                    schema.name.clone(),
                    (frame.w / 2.0).max(0.0),
                    SCHEMA_FONT_SIZE * zoom,
                )
            }),
            accent: if has_entity_colors {
                diagram
                    .layout
                    .entity_colors
                    .get(&entity_id)
                    .copied()
                    .unwrap_or(Rgba8::NEUTRAL)
            } else {
                Rgba8::NEUTRAL
            },
            fill: CARD_FILL,
            border: CARD_BORDER,
            selected: selected.contains(&entity_id),
            hovered: view.hover == Some(HitOwner::Entity(entity_id)),
            dragging: dragging_entity(&entity_id),
            collapsed,
            locked: cache.visibility.is_locked(entity_id),
            has_comment: entity_has_comment(entity),
            rows,
        });
    }

    // Ports: a column port on both edges of every row, or two side anchors
    // for a collapsed card.
    if zoom >= PORTS_MIN_ZOOM && !list.cards.is_empty() {
        let estimated_ports: usize = list
            .cards
            .iter()
            .map(|c| {
                if c.collapsed {
                    2
                } else {
                    diagram
                        .entities
                        .get(&c.entity)
                        .map_or(0, |e| e.columns.len() * 2)
                }
            })
            .sum();
        list.ports.reserve(estimated_ports);
        for (&(_, entity_id, world_rect), card) in visible_cards.iter().zip(list.cards.iter()) {
            let eligible_target = view.connect_target == Some(entity_id);
            if card.collapsed {
                let middle = world_rect.origin.y + world_rect.size.h / 2;
                for side in [Side::Left, Side::Right] {
                    let position = port_position(world_rect, middle, side);
                    list.ports.push(PortDraw {
                        entity: entity_id,
                        column: None,
                        position: at(position),
                        side,
                        highlighted: eligible_target,
                        hovered: view.hover == Some(HitOwner::CardPort(entity_id, side)),
                    });
                }
            } else {
                let Some(entity) = diagram.entities.get(&entity_id) else {
                    continue;
                };
                for (ordinal, &column) in entity.columns.iter().enumerate() {
                    let row_y = row_center_y(world_rect, ordinal);
                    let col_hovered = view.hover == Some(HitOwner::Port(entity_id, column));
                    for side in [Side::Left, Side::Right] {
                        let position = port_position(world_rect, row_y, side);
                        list.ports.push(PortDraw {
                            entity: entity_id,
                            column: Some(column),
                            position: at(position),
                            side,
                            highlighted: eligible_target,
                            hovered: col_hovered,
                        });
                    }
                }
            }
        }
    }

    // Notes, above the cards.
    list.notes.reserve(visible_notes.len());
    for &(note_id, world_rect) in &visible_notes {
        let Some(note) = diagram.notes.get(&note_id) else {
            continue;
        };
        let rect = screen_rect(world_rect);
        list.notes.push(NoteDraw {
            note: note.id,
            rect,
            fill: note.style.color,
            border: CARD_BORDER,
            text: TextRun::new(
                note.text.clone(),
                rect.w.max(0.0),
                note.style.font_size.f64() * zoom,
            ),
            selected: selected_notes.contains(&note.id),
            hovered: view.hover == Some(HitOwner::Note(note.id)),
            dragging: previews.notes.contains_key(&note.id),
        });
    }

    // Overlays: drag outlines, selection, hover, handles, guides, marquee,
    // connect preview and target, then remote selection outlines and ghosts.
    let push_outline = |rect: ScreenRect,
                        is_selected: bool,
                        is_hovered: bool,
                        is_dragging: bool,
                        out: &mut Vec<OverlayDraw>| {
        if is_dragging {
            out.push(OverlayDraw::DragOutline { rect });
        }
        if is_selected {
            out.push(OverlayDraw::SelectionOutline { rect });
        } else if is_hovered {
            out.push(OverlayDraw::HoverOutline { rect });
        }
    };
    let any_card_overlay = !selected.is_empty()
        || matches!(view.hover, Some(HitOwner::Entity(_)))
        || !previews.positions.is_empty()
        || !previews.sizes.is_empty();
    if any_card_overlay {
        for card in &list.cards {
            if card.dragging || card.selected || card.hovered {
                push_outline(
                    card.frame,
                    card.selected,
                    card.hovered,
                    card.dragging,
                    &mut list.overlays,
                );
            }
        }
    }
    let any_note_overlay = !selected_notes.is_empty()
        || matches!(view.hover, Some(HitOwner::Note(_)))
        || !previews.notes.is_empty();
    if any_note_overlay {
        for note in &list.notes {
            if note.dragging || note.selected || note.hovered {
                push_outline(
                    note.rect,
                    note.selected,
                    note.hovered,
                    note.dragging,
                    &mut list.overlays,
                );
            }
        }
    }
    let any_area_overlay = !selected_areas.is_empty()
        || matches!(view.hover, Some(HitOwner::Area(_)))
        || !previews.areas.is_empty();
    if any_area_overlay {
        // Emit area overlays in deterministic AreaId order (matching `cache.area_rects`).
        let mut area_outlines: Vec<(AreaId, ScreenRect, bool, bool, bool)> = Vec::new();
        for area in &list.areas {
            if area.dragging || area.selected || area.hovered {
                area_outlines.push((
                    area.area,
                    area.rect,
                    area.selected,
                    area.hovered,
                    area.dragging,
                ));
            }
        }
        if area_outlines.len() > 1 {
            area_outlines.sort_unstable_by_key(|&(id, ..)| id);
        }
        for (_, rect, is_selected, is_hovered, is_dragging) in area_outlines {
            push_outline(
                rect,
                is_selected,
                is_hovered,
                is_dragging,
                &mut list.overlays,
            );
        }
    }
    for handle in options.handles {
        if let Some(rect) = cache.handle_bounds(handle)
            && on_screen(rect)
        {
            list.overlays.push(OverlayDraw::Handle {
                rect: screen_rect(rect),
                handle: *handle,
            });
        }
    }
    for guide in options.snap_guides {
        list.overlays.push(OverlayDraw::SnapGuide {
            from: at(guide.from),
            to: at(guide.to),
        });
    }
    if let Some(marquee) = view.marquee {
        list.overlays.push(OverlayDraw::Marquee {
            rect: screen_rect(marquee),
        });
    }
    if let Some((source, current)) = view.connect {
        let options = RouteOptions::default();
        let side = match source.side {
            Side::Left => Side::Right,
            Side::Right => Side::Left,
            Side::Top => Side::Bottom,
            Side::Bottom => Side::Top,
        };
        let polyline = route::route(
            Port {
                position: source.position,
                side: source.side,
            },
            Port {
                position: current,
                side,
            },
            &[],
            &[],
            &options,
        );
        list.overlays.push(OverlayDraw::ConnectPreview {
            polyline: polyline.iter().map(|p| at(*p)).collect(),
            color: Rgba8::NEUTRAL,
        });
    }
    if let Some(target) = view.connect_target
        && let Some(rect) = cache.card_rects.get(&target).copied()
    {
        list.overlays.push(OverlayDraw::ConnectTarget {
            rect: screen_rect(rect),
        });
    }
    for remote in options.remote_selections {
        for entity_id in &remote.entities {
            if let Some(rect) = cache.card_rects.get(entity_id).copied() {
                list.overlays.push(OverlayDraw::RemoteSelection {
                    rect: screen_rect(rect),
                    color: remote.color,
                });
            }
        }
    }
    for remote in options.remote_drags {
        if let Some(size) = cache.card_size(remote.entity) {
            list.overlays.push(OverlayDraw::RemoteDrag {
                rect: screen_rect(Rect::new(remote.position, size)),
                color: remote.color,
                label: TextRun::new(remote.label.clone(), 120.0, 11.0 * zoom),
            });
        }
    }

    // Remote cursors (top layer).
    for cursor in &view.cursors {
        let position = at(cursor.position);
        list.cursors.push(CursorDraw {
            position,
            color: cursor.color,
            label: TextRun::new(cursor.label.clone(), 120.0, 11.0 * zoom),
        });
    }

    list
}

/// The `(start, end)` cardinality labels for a relationship.
///
/// Variant names read **source:target**, matching the SVG exporter
/// (`sqlly-diagram-io` `cardinality_markers`) and the importers, which tag a
/// foreign key's child→parent edge `ManyToOne`: the child end shows the many
/// marker. So `OneToMany` puts `1` where the edge starts and `*` where it
/// ends, and `ManyToOne` is the reverse.
pub fn cardinality_labels(
    cardinality: sqlly_diagram_model::Cardinality,
) -> (&'static str, &'static str) {
    use sqlly_diagram_model::Cardinality;
    match cardinality {
        Cardinality::OneToOne => ("1", "1"),
        Cardinality::OneToMany => ("1", "*"),
        Cardinality::ManyToOne => ("*", "1"),
        Cardinality::ManyToMany => ("*", "*"),
    }
}

/// The labels drawn at the two ends of a relationship: [`cardinality_labels`],
/// with `0..1` for the parent of a foreign key whose columns may be NULL, since
/// such a row may have no parent.
#[must_use]
pub fn relationship_labels(
    diagram: &Diagram,
    relationship: &sqlly_diagram_model::Relationship,
) -> (&'static str, &'static str) {
    let (start, end) = cardinality_labels(relationship.cardinality);
    let optional = relationship.kind == RelationshipKind::ForeignKey
        && diagram
            .entities
            .get(&relationship.source_entity)
            .is_some_and(|child| {
                relationship
                    .column_pairs
                    .iter()
                    .filter_map(|(column, _)| child.column_data.get(column))
                    .any(|column| column.nullable)
            });
    if optional && end == "1" {
        (start, "0..1")
    } else {
        (start, end)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfix::{Fixture, fx, px as mpx, uuid, viewport};
    use sqlly_diagram_model::{
        EntityKind, Point as ModelPoint, Rect as ModelRect, Schema, SchemaId, Size as ModelSize,
    };

    fn empty_view<'a>(
        filters: &'a ViewFilters,
        drag: &'a BTreeMap<EntityId, Point>,
    ) -> SceneView<'a> {
        SceneView {
            selection: &[],
            selected_relationships: &[],
            hover: None,
            drag_positions: drag,
            marquee: None,
            connect: None,
            connect_target: None,
            cursors: Vec::new(),
            filters,
        }
    }

    #[test]
    fn viewport_culling_omits_offscreen_cards_notes_areas_and_edges() {
        let (f, mut diagram) = Fixture::build();
        // Add a far-off-screen entity, note, and area at (5000, 5000).
        let far_entity = EntityId::new(uuid(100));
        let mut far_ent = diagram.entities[&f.users].clone();
        far_ent.id = far_entity;
        far_ent.name = "far_table".into();
        diagram.entities.insert(far_entity, far_ent);
        diagram.layout.positions.insert(
            far_entity,
            ModelPoint {
                x: mpx(5000.0),
                y: mpx(5000.0),
            },
        );
        diagram.layout.sizes.insert(
            far_entity,
            ModelSize {
                w: mpx(180.0),
                h: mpx(80.0),
            },
        );

        let far_note = NoteId::new(uuid(101));
        let mut note = diagram.notes[&f.note].clone();
        note.id = far_note;
        note.rect = ModelRect {
            origin: ModelPoint {
                x: mpx(5000.0),
                y: mpx(5200.0),
            },
            size: ModelSize {
                w: mpx(120.0),
                h: mpx(48.0),
            },
        };
        diagram.notes.insert(far_note, note);

        let far_area = AreaId::new(uuid(102));
        let mut area = diagram.areas[&f.area].clone();
        area.id = far_area;
        area.name = "Far".into();
        area.members = vec![far_entity];
        area.rect = ModelRect {
            origin: ModelPoint {
                x: mpx(4950.0),
                y: mpx(4950.0),
            },
            size: ModelSize {
                w: mpx(300.0),
                h: mpx(300.0),
            },
        };
        diagram.areas.insert(far_area, area);

        let filters = ViewFilters::default();
        let drag = BTreeMap::new();
        let mut cache = SceneCache::new();
        // Viewport is 800x600 at origin (pan 0,0, zoom 1.0): only the origin
        // cluster is visible.
        let list = build_scene(
            &diagram,
            &Camera::default(),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert_eq!(list.cards.len(), 2);
        assert!(list.cards.iter().all(|c| c.entity != far_entity));
        assert_eq!(list.notes.len(), 1);
        assert_eq!(list.notes[0].note, f.note);
        assert_eq!(list.areas.len(), 1);
        assert_eq!(list.areas[0].area, f.area);
        assert_eq!(list.edges.len(), 1);

        // Pan far away where nothing exists: every object layer is culled.
        let far_cam = Camera::new(Point::new(fx(20_000.0), fx(20_000.0)), 1.0);
        let culled = build_scene(
            &diagram,
            &far_cam,
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(culled.cards.is_empty());
        assert!(culled.notes.is_empty());
        assert!(culled.areas.is_empty());
        assert!(culled.edges.is_empty());
        assert!(culled.ports.is_empty());
    }

    #[test]
    fn zoom_lod_tiers_collapse_detail_while_preserving_hit_testing() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let drag = BTreeMap::new();
        let mut cache = SceneCache::new();

        // Full detail (zoom = 1.0): grid, rows, badges, ports, edge labels all present.
        let full = build_scene(
            &diagram,
            &Camera::with_zoom(1.0),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(full.background.grid.is_some());
        assert!(full.cards.iter().all(|c| !c.rows.is_empty()));
        assert!(
            full.cards
                .iter()
                .any(|c| c.rows.iter().any(|r| !r.badges.is_empty()))
        );
        assert!(!full.ports.is_empty());
        assert!(
            full.edges
                .iter()
                .all(|e| e.start_cardinality.is_some() && e.end_cardinality.is_some())
        );

        // Compact / mid detail (zoom = 0.65): rows + ports stay, badges + edge labels drop.
        let compact = build_scene(
            &diagram,
            &Camera::with_zoom(0.65),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(compact.background.grid.is_some());
        assert!(compact.cards.iter().all(|c| !c.rows.is_empty()));
        assert!(
            compact
                .cards
                .iter()
                .all(|c| c.rows.iter().all(|r| r.badges.is_empty()))
        );
        assert!(!compact.ports.is_empty());
        assert!(
            compact
                .edges
                .iter()
                .all(|e| e.start_cardinality.is_none() && e.end_cardinality.is_none())
        );

        // Silhouette tier (zoom = 0.3): rows + ports + badges + labels dropped,
        // card frames/titles and grid stay.
        let silhouette = build_scene(
            &diagram,
            &Camera::with_zoom(0.3),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(silhouette.background.grid.is_some());
        assert_eq!(silhouette.cards.len(), 2);
        assert!(silhouette.cards.iter().all(|c| c.rows.is_empty()));
        assert!(silhouette.cards.iter().all(|c| !c.title.content.is_empty()));
        assert!(silhouette.ports.is_empty());

        // Ultra-low zoom (zoom = 0.15): grid also drops, hit testing still finds cards.
        let ultra = build_scene(
            &diagram,
            &Camera::with_zoom(0.15),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(ultra.background.grid.is_none());
        assert_eq!(ultra.cards.len(), 2);
        assert!(ultra.cards.iter().all(|c| c.rows.is_empty()));
        let hit = cache.hit(Point::new(fx(100.0), fx(80.0)));
        assert_eq!(
            hit.map(|(owner, _)| owner),
            Some(HitOwner::Entity(f.users)),
            "hit testing must stay intact at silhouette zoom"
        );
    }

    #[test]
    fn visibility_filtering_excludes_hidden_items_without_modifying_diagram() {
        let (f, mut diagram) = Fixture::build();
        let other_schema = SchemaId::new(uuid(200));
        diagram.schemas.insert(
            other_schema,
            Schema {
                id: other_schema,
                source: None,
                name: "analytics".into(),
                comment: None,
                comparison: diagram.schemas[&f.schema].comparison,
            },
        );
        let view_entity = EntityId::new(uuid(201));
        let mut ent = diagram.entities[&f.users].clone();
        ent.id = view_entity;
        ent.schema = other_schema;
        ent.kind = EntityKind::View;
        ent.name = "daily_metrics".into();
        diagram.entities.insert(view_entity, ent);
        diagram.layout.positions.insert(
            view_entity,
            ModelPoint {
                x: mpx(40.0),
                y: mpx(160.0),
            },
        );
        let snapshot = diagram.clone();

        let drag = BTreeMap::new();
        let mut cache = SceneCache::new();

        // Hide the analytics schema.
        let mut filters = ViewFilters::default();
        filters.hidden_schemas.push(other_schema);
        let list = build_scene(
            &diagram,
            &Camera::default(),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert_eq!(list.cards.len(), 2);
        assert!(list.cards.iter().all(|c| c.entity != view_entity));

        // Hide a single entity -> its relationship disappears too.
        let mut filters = ViewFilters::default();
        filters.hidden_entities.push(f.orders);
        let list = build_scene(
            &diagram,
            &Camera::default(),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(list.cards.iter().all(|c| c.entity != f.orders));
        assert!(list.edges.is_empty());

        // Hide the area -> both area and its member entities disappear.
        let mut filters = ViewFilters::default();
        filters.hidden_areas.push(f.area);
        let list = build_scene(
            &diagram,
            &Camera::default(),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert!(list.areas.is_empty());
        assert_eq!(list.cards.len(), 1);
        assert_eq!(list.cards[0].entity, view_entity);

        // Hide relationships globally -> cards stay, edges vanish.
        let filters = ViewFilters {
            hide_relationships: true,
            ..ViewFilters::default()
        };
        let list = build_scene(
            &diagram,
            &Camera::default(),
            viewport(),
            empty_view(&filters, &drag),
            &mut cache,
        );
        assert_eq!(list.cards.len(), 3);
        assert!(list.edges.is_empty());

        // Canonical Diagram is untouched.
        assert_eq!(diagram, snapshot);
    }

    #[test]
    fn incremental_note_and_area_previews_do_not_leak_regions_and_revert_cleanly() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let vis = VisibilityOptions::default();
        let mut cache = SceneCache::new();

        cache.sync_scene(&diagram, &filters, &vis, &DragPreview::default());
        let initial_regions = cache.stats().regions;
        let orig_note = cache.note_rect(f.note).expect("note rect");
        let orig_area = cache.area_rect(f.area).expect("area rect");

        let moved_note = orig_note.translate(fx(30.0), fx(20.0));
        let moved_area = orig_area.translate(fx(50.0), fx(40.0));
        let mut preview = DragPreview::default();
        preview.notes.insert(f.note, moved_note);
        preview.areas.insert(f.area, moved_area);

        cache.sync_scene(&diagram, &filters, &vis, &preview);
        assert_eq!(
            cache.stats().regions,
            initial_regions,
            "no leaked R-tree regions"
        );
        assert_eq!(cache.note_rect(f.note), Some(moved_note));
        assert_eq!(cache.area_rect(f.area), Some(moved_area));
        assert_eq!(cache.stats().incremental_syncs, 1);

        // Clearing previews must restore both note and area rects cleanly.
        cache.sync_scene(&diagram, &filters, &vis, &DragPreview::default());
        assert_eq!(cache.stats().regions, initial_regions);
        assert_eq!(cache.note_rect(f.note), Some(orig_note));
        assert_eq!(cache.area_rect(f.area), Some(orig_area));
    }

    #[test]
    fn generation_hint_and_incremental_commit_match_cold_rebuild() {
        let (f, mut diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let drag = BTreeMap::new();
        let camera = Camera::default();
        let mut cache = SceneCache::new();

        // Build at generation 1.
        let list1 = build_scene_with_generation(
            &diagram,
            1,
            &camera,
            viewport(),
            empty_view(&filters, &drag),
            &SceneOptions::default(),
            &mut cache,
        );
        assert_eq!(cache.stats().full_rebuilds, 1);

        // Repeat at generation 1: zero rebuilds and identical DrawList.
        let list1_again = build_scene_with_generation(
            &diagram,
            1,
            &camera,
            viewport(),
            empty_view(&filters, &drag),
            &SceneOptions::default(),
            &mut cache,
        );
        assert_eq!(list1, list1_again);
        assert_eq!(cache.stats().full_rebuilds, 1);

        // Mutate 1 card position and bump generation to 2: must match a cold rebuild bit-for-bit.
        diagram.layout.positions.insert(
            f.orders,
            ModelPoint {
                x: mpx(420.0),
                y: mpx(110.0),
            },
        );
        let incremental = build_scene_with_generation(
            &diagram,
            2,
            &camera,
            viewport(),
            empty_view(&filters, &drag),
            &SceneOptions::default(),
            &mut cache,
        );
        let mut cold_cache = SceneCache::new();
        let cold = build_scene(
            &diagram,
            &camera,
            viewport(),
            empty_view(&filters, &drag),
            &mut cold_cache,
        );
        assert_eq!(incremental, cold);
        assert_eq!(cache.content_bounds(), cold_cache.content_bounds());
    }

    #[test]
    fn evict_cheap_routes_preserves_full_quality_cache_entries() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let vis = VisibilityOptions::default();
        let mut cache = SceneCache::new();

        cache.sync_scene(&diagram, &filters, &vis, &DragPreview::default());
        assert_eq!(cache.stats().routes_computed, 1);

        let mut preview = DragPreview::default();
        preview
            .positions
            .insert(f.orders, Point::new(fx(400.0), fx(90.0)));
        cache.sync_scene(&diagram, &filters, &vis, &preview);
        assert_eq!(cache.stats().routes_computed, 2);

        cache.evict_cheap_routes();
        cache.sync_scene(&diagram, &filters, &vis, &DragPreview::default());
        assert_eq!(
            cache.stats().routes_computed,
            2,
            "returning to original positions must hit preserved full-quality route cache"
        );
        assert!(cache.stats().route_cache_hits >= 1);
    }

    #[test]
    fn a_nullable_foreign_key_says_the_parent_is_optional() {
        let (_, mut diagram) = Fixture::build();
        let id = *diagram.relationships.keys().next().expect("a relationship");
        let relationship = diagram.relationships.get_mut(&id).expect("relationship");
        relationship.kind = RelationshipKind::ForeignKey;
        relationship.cardinality = sqlly_diagram_model::Cardinality::ManyToOne;
        let child = relationship.source_entity;
        let column = relationship.column_pairs[0].0;
        for (nullable, labels) in [(false, ("*", "1")), (true, ("*", "0..1"))] {
            diagram
                .entities
                .get_mut(&child)
                .and_then(|e| e.column_data.get_mut(&column))
                .expect("child column")
                .nullable = nullable;
            assert_eq!(
                relationship_labels(&diagram, &diagram.relationships[&id]),
                labels
            );
        }
    }
}
