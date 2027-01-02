//! `sqlly-diagram-scene` — renderer-neutral draw lists, flat primitive streams
//! and the canvas interaction controller for SQLLY Diagram Studio (Spec §9).
//!
//! The crate turns `(&Diagram, &Camera, view state)` into an ordered
//! [`draw::DrawList`] (and flat [`primitive::PrimitiveList`]) of viewport-space
//! primitives, and owns the interaction controller that routes pointer input to
//! abstract [`controller::CanvasAction`]s a host (GPUI, browser Canvas2D)
//! stages through its session. It is pure: no GPUI, no rendering backend, no
//! clock, no RNG — so it compiles for `wasm32-unknown-unknown` and every draw
//! list is deterministic.
//!
//! - [`arrange`]: snapping, alignment, distribution and resize math.
//! - [`controller`]: [`controller::SceneController`], the press/move/release
//!   state machine producing [`controller::CanvasAction`]s; hit priority is
//!   the geometry crate's (handles/ports > cards > edges > background).
//! - [`draw`]: the structured scene types and z-ordered [`draw::DrawList`].
//! - [`hash`]: deterministic word-wise hashing for cache fingerprints.
//! - [`lod`]: the zoom thresholds that collapse card detail (Spec §9 LOD).
//! - [`minimap`]: pure, aspect-preserving minimap world/screen and click-to-camera math.
//! - [`primitive`]: [`primitive::PrimitiveList`] and
//!   [`primitive::build_primitives`], lowering a [`draw::DrawList`] into a flat
//!   renderer-neutral primitive stream with IDs and explicit z-order.
//! - [`scene`]: [`scene::build_scene`], [`scene::build_scene_with_options`] and
//!   [`scene::SceneCache`] (spatial index for culling and hit testing, route
//!   cache for cheap drag frames).
//! - [`text`]: [`text::TextMeasurer`] and the deterministic
//!   [`text::FallbackMeasurer`].
//! - [`visibility`][]: [`visibility::VisibilityOptions`],
//!   [`visibility::Visibility`] and [`visibility::effective_visibility`].
//!
//! # Z-order
//!
//! A [`draw::DrawList`] fixes the layer order by section: background grid <
//! areas < edges < cards < ports < notes < overlays < remote cursors. Within
//! a section, iteration follows the diagram's `BTreeMap`s (ID order) and the
//! layout's documented `z_order` semantics, so the same inputs always produce
//! the same list.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod arrange;
pub mod controller;
pub mod draw;
pub mod hash;
pub mod lod;
pub mod minimap;
pub mod primitive;
pub mod scene;
pub mod text;
pub mod visibility;

#[cfg(test)]
pub(crate) mod testfix;

pub use arrange::{
    Align, AlignKind, DistributeAxis, ResizeHandle, SnapGuide, SnapOptions, SnapResult,
    align_moves, distribute_moves, resize_anchor, resize_rect, snap_translation,
};
pub use controller::{
    CanvasAction, CanvasModifiers, DragState, HandleId, HitOwner, PointerButton, PortAnchor,
    ResizeTarget, SceneController,
};
pub use draw::{
    AreaDraw, BackgroundDraw, Badge, CardDraw, ColumnRowDraw, CursorDraw, DrawList, EdgeDraw,
    EdgeKind, GridDraw, NoteDraw, OverlayDraw, PortDraw, Rect, TextRun,
};
pub use lod::{
    BADGES_MIN_ZOOM, CARD_ROWS_MIN_ZOOM, EDGE_LABELS_MIN_ZOOM, GRID_MIN_ZOOM, PORTS_MIN_ZOOM,
};
pub use minimap::{
    MinimapTransform, minimap_click_to_camera, minimap_screen_to_world, minimap_transform,
    minimap_viewport_rect, minimap_world_rect_to_screen, minimap_world_to_screen,
};
pub use primitive::{
    IconKind, Layer, Primitive, PrimitiveId, PrimitiveItem, PrimitiveList, PrimitiveOwner, Stroke,
    TextAlign, TextWeight, build_primitives,
};
pub use scene::{
    DragPreview, HitInfo, RemoteCursor, RemoteDrag, RemoteSelection, SceneCache, SceneCacheStats,
    SceneOptions, SceneView, build_scene, build_scene_with_generation, build_scene_with_options,
    card_rect, cardinality_labels, default_card_size, draw_order, geom_point, geom_rect, geom_size,
    grid_for, is_collapsed, measured_card_size, model_point, model_rect, model_size,
    relationship_labels, visible_rect,
};
pub use text::{FALLBACK_MEASURER, FallbackMeasurer, TextMeasurer};
pub use visibility::{Neighborhood, Visibility, VisibilityOptions, effective_visibility};
