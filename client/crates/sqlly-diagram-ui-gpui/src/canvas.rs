//! Canvas rendering and interaction for SQLLY Diagram Studio.
//!
//! # What the canvas owns
//!
//! [`DiagramCanvas`] is a gpui view that paints the renderer-neutral
//! [`sqlly_diagram_scene::DrawList`] produced from the session's *optimistic*
//! document ([`DiagramSession::optimistic`]) — never the confirmed layer
//! alone, so pending intents are visible while in flight — and translates
//! pointer/keyboard input into commands staged through the session.
//!
//! Every mutation goes through [`DiagramSession::submit_with_id`] via
//! [`commands`] (Spec §1: the UI never mutates canonical state); the camera,
//! selection, minimap visibility, and filters are local `PersonalView` state.

mod marks;
mod paint;

use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{BTreeMap, HashSet};
use std::hash::{Hash as _, Hasher as _};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use gpui::{
    App, Bounds, ClickEvent, Context, DismissEvent, EventEmitter, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement as _, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, ParentElement as _, PinchEvent, Pixels, Point, Render, ScrollEvent, SharedString,
    Styled as _, Subscription, Window, anchored, deferred, div, point, px,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use gpui_component::{ActiveTheme, Disableable as _, IconName, Selectable as _, Sizable as _};
use sqlly_diagram_client::DiagramSession;
use sqlly_diagram_client::engine_api as engine;
use sqlly_diagram_client::presence::presence_color;
use sqlly_diagram_geometry::layout::LayoutMode;
use sqlly_diagram_geometry::route::Side;
use sqlly_diagram_geometry::{
    Camera, Fixed, Point as GeoPoint, Rect as GeoRect, ScreenPos, Size as GeoSize, UNITS_PER_PIXEL,
};
use sqlly_diagram_model::{
    Cardinality, DisplayMode, EntityId, LogicalPx, Point as ModelPoint, Provenance,
    Rect as ModelRect, Relationship, RelationshipId, RelationshipKind, Rgba8, Size as ModelSize,
};
use sqlly_diagram_scene::arrange::{Align, DistributeAxis};
use sqlly_diagram_scene::minimap::{
    minimap_click_to_camera, minimap_transform, minimap_viewport_rect,
};
use sqlly_diagram_scene::{
    CanvasAction, CanvasModifiers, DragState, DrawList, HitOwner, PointerButton,
    Rect as SceneScreenRect, RemoteCursor, RemoteDrag, RemoteSelection, ResizeTarget,
    SceneController, SceneOptions, SceneView, build_scene_with_options,
};
use uuid::Uuid;

pub use crate::canvas::marks::{CanvasMarks, EntityMark, MarkKind};
use crate::canvas::paint::{MinimapSnapshot, ShapedLineCache, paint_draw_list, paint_minimap};
use crate::panels::{InspectorTarget, StagedSubmission, commands, fmt};

/// How far a wheel notch pans, in logical px per point of scroll delta.
const WHEEL_PAN_SPEED: f64 = 24.0;
/// Zoom increment per wheel notch / key press.
const ZOOM_STEP: f64 = 1.2;
/// Wheel notches between 1.0 and the next zoom step.
const ZOOM_WHEEL_DIVISOR: f64 = 240.0;
/// The nominal viewport (logical px) before the first paint fixes the real
/// bounds.
const NOMINAL_VIEWPORT: (f64, f64) = (800.0, 600.0);
/// Keyboard nudge step in logical px (Shift multiplies by 4).
const NUDGE_STEP_PX: i64 = 4;
/// Offset applied when duplicating or pasting entities (32 logical px).
const DUPLICATE_OFFSET: ModelPoint = ModelPoint {
    x: LogicalPx(32 * UNITS_PER_PIXEL),
    y: LogicalPx(32 * UNITS_PER_PIXEL),
};
/// Default size for notes created from canvas context menu (180x100 logical px).
const DEFAULT_NOTE_SIZE: ModelSize = ModelSize {
    w: LogicalPx(180 * UNITS_PER_PIXEL),
    h: LogicalPx(100 * UNITS_PER_PIXEL),
};
/// Default size for empty areas created from canvas context menu (260x180 logical px).
const DEFAULT_AREA_SIZE: ModelSize = ModelSize {
    w: LogicalPx(260 * UNITS_PER_PIXEL),
    h: LogicalPx(180 * UNITS_PER_PIXEL),
};
/// Padding around selected entities when grouping them into an area (24 logical px).
const GROUP_AREA_PADDING_PX: i64 = 24 * UNITS_PER_PIXEL;
/// Interactive minimap dimensions in logical px.
const MINIMAP_WIDTH: f64 = 160.0;
const MINIMAP_HEIGHT: f64 = 104.0;
const MINIMAP_PADDING: f64 = 8.0;

/// Events emitted by [`DiagramCanvas`] so the studio shell can record undo
/// history, surface staging errors, and synchronize toolbar/panel state.
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasEvent {
    /// A canvas edit was staged through the session (carrying its undo pair).
    Staged(StagedSubmission),
    /// A canvas edit could not be staged (localized error message).
    ActionFailed(String),
    /// The canvas updated local entity/relationship selection.
    SelectionChanged,
    /// Relationship draw-mode was changed from the canvas (e.g. Escape).
    RelationshipModeChanged(bool),
    /// An annotation (Note or Area) was selected or deselected on the canvas.
    AnnotationSelected(Option<InspectorTarget>),
}

/// Cache key for skipping `build_scene_with_options` on unrelated repaints.
#[derive(Clone, Copy, PartialEq, Eq)]
struct SceneCacheKey {
    diagram_id: Option<sqlly_diagram_model::DiagramId>,
    optimistic_generation: u64,
    pan_x: i64,
    pan_y: i64,
    zoom_bits: u64,
    viewport_w: i64,
    viewport_h: i64,
    filters_hash: u64,
    selection_hash: u64,
    hover: Option<HitOwner>,
    drag_revision: u64,
    presence_hash: u64,
    visibility_hash: u64,
}

/// Cached minimap world-space geometry projected into minimap-local coords.
/// Pan and zoom reuse `areas` and `entities` in O(1), only updating the
/// viewport indicator rect.
struct CachedMinimapWorld {
    key: (u64, u64, u64, u64),
    content: GeoRect,
    areas: Arc<[(SceneScreenRect, Rgba8)]>,
    entities: Arc<[(SceneScreenRect, bool)]>,
}

/// The canvas view: scene painting plus all canvas interactions.
pub struct DiagramCanvas {
    /// The collaboration session this canvas edits (shared with the studio
    /// shell; the canvas never touches the confirmed layer directly).
    session: gpui::Entity<DiagramSession>,
    /// Renderer-neutral interaction controller (camera, drags, hit testing,
    /// geometry caches).
    controller: SceneController,
    /// Keyboard focus for the canvas-level shortcuts.
    focus: FocusHandle,
    /// The canvas element's window bounds, captured at prepaint time.
    canvas_bounds: Cell<Option<Bounds<Pixels>>>,
    /// The minimap element's window bounds, captured at prepaint time.
    minimap_bounds: Cell<Option<Bounds<Pixels>>>,
    /// True while the user is dragging inside the minimap to pan.
    minimap_dragging: bool,
    /// The draw list built by the last render (shared via `Arc` so no
    /// per-frame deep clone occurs).
    last_build: Arc<DrawList>,
    /// Cache key matching [`Self::last_build`].
    scene_cache_key: Option<SceneCacheKey>,
    /// Optimistic generation when `self.controller.cache` was last synced.
    last_synced_generation: Option<u64>,
    /// Monotonically incremented whenever drag state, drag previews, marquee,
    /// connect line, or handles change.
    drag_revision: u64,
    /// True when a remote drag preview was staged and must be cleared on release/cancel.
    drag_preview_staged: bool,
    /// Cached minimap world-space rects keyed by `(optimistic_generation, drag_revision, selection_hash, filters_hash)`.
    minimap_cache: Option<CachedMinimapWorld>,
    /// Cached zoom HUD label keyed by `(rounded_percent, current_language)`.
    zoom_label_cache: Option<(i64, sqlly_i18n::Language, SharedString)>,
    /// When `true`, the next render with valid canvas bounds automatically fits
    /// the diagram content into the viewport.
    pending_fit: bool,
    /// Persistent shaped-line cache shared with the paint callback.
    text_cache: Arc<Mutex<ShapedLineCache>>,
    /// Epoch for the session's `now_ms` timeline (the host supplies the
    /// clock; the session itself never reads one).
    epoch: Instant,
    /// Whether relationship draw-mode is active (dragging from any card starts
    /// a relationship connect drag).
    relationship_mode: bool,
    /// Internal clipboard for Cmd/Ctrl+C -> Cmd/Ctrl+V entity duplication.
    copied_entities: Vec<EntityId>,
    /// Active right-click context menu and its window anchor position.
    context_menu: Option<(gpui::Entity<PopupMenu>, Point<Pixels>)>,
    context_menu_dismiss: Option<Subscription>,
    /// What the last comparison with the database found, drawn over the cards.
    marks: Option<Arc<CanvasMarks>>,
}

impl EventEmitter<CanvasEvent> for DiagramCanvas {}

impl Focusable for DiagramCanvas {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl DiagramCanvas {
    /// Builds the canvas for `session`. The camera starts at the session's
    /// stored `PersonalView` camera.
    pub fn new(
        session: gpui::Entity<DiagramSession>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let camera_state = session.read(cx).view().camera;
        let mut controller = SceneController::new();
        controller.camera = Camera::new(
            GeoPoint::new(
                Fixed::from_raw(camera_state.pan.x.0),
                Fixed::from_raw(camera_state.pan.y.0),
            ),
            camera_state.zoom,
        );
        let selection = session.read(cx).view().selection.clone();
        let relationships = session.read(cx).view().selected_relationships.clone();
        controller.set_selection(selection, relationships);
        DiagramCanvas {
            session,
            controller,
            focus: cx.focus_handle(),
            canvas_bounds: Cell::new(None),
            minimap_bounds: Cell::new(None),
            minimap_dragging: false,
            last_build: Arc::new(DrawList::default()),
            scene_cache_key: None,
            last_synced_generation: None,
            drag_revision: 0,
            drag_preview_staged: false,
            minimap_cache: None,
            zoom_label_cache: None,
            pending_fit: false,
            text_cache: Arc::new(Mutex::new(ShapedLineCache::new())),
            epoch: Instant::now(),
            relationship_mode: false,
            copied_entities: Vec::new(),
            context_menu: None,
            context_menu_dismiss: None,
            marks: None,
        }
    }

    /// True while a minimap drag or canvas drag interaction is active.
    #[inline]
    fn is_dragging(&self) -> bool {
        self.minimap_dragging || !matches!(self.controller.drag, DragState::None)
    }

    #[inline]
    fn bump_drag_revision(&mut self) {
        self.drag_revision = self.drag_revision.wrapping_add(1);
    }

    /// Whether relationship draw-mode is active on this canvas.
    #[must_use]
    pub fn relationship_mode(&self) -> bool {
        self.relationship_mode
    }

    /// Enables or disables relationship draw-mode. Turning it off also cancels
    /// any in-flight connect drag.
    pub fn set_relationship_mode(&mut self, on: bool, cx: &mut Context<Self>) {
        if self.relationship_mode == on {
            return;
        }
        self.relationship_mode = on;
        if !on && matches!(self.controller.drag, DragState::Connect { .. }) {
            self.controller.cancel();
            self.bump_drag_revision();
        }
        cx.notify();
    }

    /// The draw list built by the most recent render.
    pub fn last_build(&self) -> &DrawList {
        &self.last_build
    }

    /// The session entity this canvas edits (the studio shell shares it with
    /// the panels).
    pub fn session(&self) -> &gpui::Entity<DiagramSession> {
        &self.session
    }

    /// The canvas element's window bounds (set once the first frame paints).
    pub fn canvas_bounds(&self) -> Option<Bounds<Pixels>> {
        self.canvas_bounds.get()
    }

    /// The current camera pan in world coordinates.
    pub fn camera_pan(&self) -> GeoPoint {
        self.controller.camera.pan
    }

    /// Selected notes in the interaction controller.
    pub fn selected_notes(&self) -> &[sqlly_diagram_model::NoteId] {
        self.controller.selected_notes()
    }

    /// Selected areas in the interaction controller.
    pub fn selected_areas(&self) -> &[sqlly_diagram_model::AreaId] {
        self.controller.selected_areas()
    }

    /// Drains the session's outbound envelopes (commands + presence) for the
    /// host's transport pump. The studio shell calls this on its own tick.
    pub fn take_outgoing(
        &mut self,
        cx: &mut Context<Self>,
    ) -> Vec<sqlly_diagram_protocol::wire::ClientEnvelope> {
        self.session
            .update(cx, |session, _| session.take_outgoing())
    }

    // ---- camera & minimap ---------------------------------------------------

    /// The current zoom factor.
    pub fn zoom(&self) -> f64 {
        self.controller.camera.zoom
    }

    /// Pointer-centric zoom (clamped by the geometry camera to 0.05–4x).
    pub fn zoom_at(&mut self, local: ScreenPos, factor: f64, cx: &mut Context<Self>) {
        self.controller.zoom_at(local, factor);
        self.store_camera(cx);
    }

    /// Zooms by whole steps around the viewport center.
    pub fn zoom_step(&mut self, factor: f64, cx: &mut Context<Self>) {
        let (w, h) = self.viewport_px();
        self.zoom_at(ScreenPos::new(w / 2.0, h / 2.0), factor, cx);
    }

    /// Resets the zoom to 1:1 around the viewport center.
    pub fn reset_zoom(&mut self, cx: &mut Context<Self>) {
        let (w, h) = self.viewport_px();
        self.controller
            .zoom_to(ScreenPos::new(w / 2.0, h / 2.0), 1.0);
        self.store_camera(cx);
    }

    /// Fits the content bounding rect (entities, notes, areas) into the
    /// viewport.
    pub fn fit_to_content(&mut self, cx: &mut Context<Self>) {
        if let Some(bounds) = self.canvas_bounds.get()
            && bounds.size.width > px(1.0)
            && bounds.size.height > px(1.0)
        {
            self.controller.viewport = GeoSize::new(
                Fixed::from_f64(f32::from(bounds.size.width) as f64).unwrap_or(Fixed::ONE),
                Fixed::from_f64(f32::from(bounds.size.height) as f64).unwrap_or(Fixed::ONE),
            );
        }
        let content = self.content_bounds(cx);
        self.controller.fit_content(content);
        self.store_camera(cx);
    }

    /// Schedules [`Self::fit_to_content`] as soon as the canvas has real
    /// window bounds (or immediately if bounds are already measured).
    pub fn schedule_fit_to_content(&mut self, cx: &mut Context<Self>) {
        if self
            .canvas_bounds
            .get()
            .is_some_and(|b| b.size.width > px(1.0) && b.size.height > px(1.0))
        {
            self.pending_fit = false;
            self.fit_to_content(cx);
            cx.notify();
        } else {
            self.pending_fit = true;
            cx.notify();
        }
    }

    /// Mirrors personal-view entity selection from the session into the canvas
    /// controller so selections initiated from the Entity List immediately show
    /// the selection outline, resize handles, and contextual bar on the canvas.
    pub fn sync_selection_from_session(&mut self, cx: &mut Context<Self>) {
        let desired = self.session.read(cx).view().selection.clone();
        if self.controller.selection != desired {
            self.controller.selection = desired;
            if !self.controller.selection.is_empty() {
                self.controller.selected_relationships.clear();
                self.controller.selected_areas.clear();
                self.controller.selected_notes.clear();
            }
            self.controller.refresh_handles();
            cx.notify();
        }
    }

    /// Centers the camera on `entity` while preserving the current zoom (or
    /// lifting it to 1.0 if extremely zoomed out).
    pub fn focus_entity(&mut self, entity: EntityId, cx: &mut Context<Self>) {
        let opt_gen = self.session.read(cx).optimistic_generation();
        let rect = if self.last_synced_generation == Some(opt_gen) {
            self.controller.cache.card_rect(entity)
        } else {
            None
        }
        .or_else(|| {
            let drag = &self.controller.drag_positions;
            self.session.read_with(cx, |session, _| {
                sqlly_diagram_scene::card_rect(session.optimistic(), entity, drag)
            })
        });
        let Some(rect) = rect else {
            return;
        };
        let (vw, vh) = self.viewport_px();
        let zoom = self.controller.camera.zoom.max(0.25);
        let center = rect.center();
        let (cx_w, cy_w) = center.as_f64();
        let pan_x = cx_w - vw / (2.0 * zoom);
        let pan_y = cy_w - vh / (2.0 * zoom);
        self.controller.camera = Camera::new(
            GeoPoint::new(
                Fixed::from_f64(pan_x).unwrap_or(Fixed::ZERO),
                Fixed::from_f64(pan_y).unwrap_or(Fixed::ZERO),
            ),
            zoom,
        );
        self.store_camera(cx);
        cx.notify();
    }

    /// Whether the interactive minimap overlay is visible.
    #[must_use]
    pub fn minimap_visible(&self, cx: &App) -> bool {
        self.session.read(cx).view().show_minimap
    }

    /// Toggles the minimap overlay in personal view state.
    pub fn toggle_minimap(&mut self, cx: &mut Context<Self>) {
        self.session.update(cx, |session, _| {
            let view = session.view_mut();
            view.show_minimap = !view.show_minimap;
        });
        cx.notify();
    }

    /// Pans the camera to center on the world point corresponding to a click at
    /// `local` inside the minimap frame (`0..MINIMAP_WIDTH`, `0..MINIMAP_HEIGHT`).
    /// Returns `true` when the camera moved.
    pub fn minimap_click(&mut self, local: ScreenPos, cx: &mut Context<Self>) -> bool {
        let content = self.content_bounds(cx);
        let frame = SceneScreenRect::new(0.0, 0.0, MINIMAP_WIDTH, MINIMAP_HEIGHT);
        let Some(next) = minimap_click_to_camera(
            local,
            content,
            frame,
            MINIMAP_PADDING,
            self.controller.camera,
            self.controller.viewport,
        ) else {
            return false;
        };
        self.controller.camera = next;
        self.store_camera(cx);
        cx.notify();
        true
    }

    /// The world bounding rect of everything drawable, or a unit rect around
    /// the origin for an empty diagram.
    pub fn content_bounds(&self, cx: &Context<Self>) -> GeoRect {
        let opt_gen = self.session.read(cx).optimistic_generation();
        if self.last_synced_generation == Some(opt_gen)
            && self.controller.drag_positions.is_empty()
            && self.controller.drag_note_rects.is_empty()
            && self.controller.drag_area_rects.is_empty()
            && let Some(bounds) = self.controller.cache.content_bounds()
        {
            return bounds;
        }
        let drag = &self.controller.drag_positions;
        self.session
            .read_with(cx, |session, _| {
                let diagram = session.optimistic();
                let entity_rects = diagram.entities.keys().filter_map(|id| {
                    if self.last_synced_generation == Some(opt_gen) {
                        self.controller
                            .cache
                            .card_rect(*id)
                            .or_else(|| sqlly_diagram_scene::card_rect(diagram, *id, drag))
                    } else {
                        sqlly_diagram_scene::card_rect(diagram, *id, drag)
                    }
                });
                let note_rects = diagram.notes.values().map(|note| {
                    if self.last_synced_generation == Some(opt_gen) {
                        self.controller
                            .cache
                            .note_rect(note.id)
                            .unwrap_or_else(|| sqlly_diagram_scene::geom_rect(note.rect))
                    } else {
                        sqlly_diagram_scene::geom_rect(note.rect)
                    }
                });
                let area_rects = diagram.areas.values().map(|area| {
                    if self.last_synced_generation == Some(opt_gen) {
                        self.controller
                            .cache
                            .area_rect(area.id)
                            .unwrap_or_else(|| sqlly_diagram_scene::geom_rect(area.rect))
                    } else {
                        sqlly_diagram_scene::geom_rect(area.rect)
                    }
                });
                GeoRect::bounding_rect(entity_rects.chain(note_rects).chain(area_rects))
            })
            .unwrap_or_else(|| GeoRect::new(GeoPoint::ORIGIN, GeoSize::new(Fixed::ONE, Fixed::ONE)))
    }

    fn build_minimap_snapshot(
        &mut self,
        optimistic_generation: u64,
        selection_hash: u64,
        filters_hash: u64,
        cx: &Context<Self>,
    ) -> MinimapSnapshot {
        let frame = SceneScreenRect::new(0.0, 0.0, MINIMAP_WIDTH, MINIMAP_HEIGHT);
        let cache_key = (
            optimistic_generation,
            self.drag_revision,
            selection_hash,
            filters_hash,
        );
        let needs_rebuild = self
            .minimap_cache
            .as_ref()
            .is_none_or(|cached| cached.key != cache_key);

        if needs_rebuild {
            let content = self
                .controller
                .cache
                .content_bounds()
                .unwrap_or_else(|| self.content_bounds(cx));
            let Some(tf) = minimap_transform(content, frame, MINIMAP_PADDING) else {
                self.minimap_cache = None;
                return MinimapSnapshot::default();
            };
            let selected_set: HashSet<EntityId> =
                self.controller.selection.iter().copied().collect();
            let drag = &self.controller.drag_positions;
            let cache = &self.controller.cache;
            let (areas, entities) = self.session.read_with(cx, |session, _| {
                let diagram = session.optimistic();
                let filters = &session.view().filters;
                let hidden_areas: HashSet<_> = filters.hidden_areas.iter().copied().collect();
                let hidden_entities: HashSet<_> = filters.hidden_entities.iter().copied().collect();
                let hidden_schemas: HashSet<_> = filters.hidden_schemas.iter().copied().collect();

                let areas: Vec<_> = diagram
                    .areas
                    .values()
                    .filter(|a| !hidden_areas.contains(&a.id))
                    .map(|a| {
                        let r = cache
                            .area_rect(a.id)
                            .unwrap_or_else(|| sqlly_diagram_scene::geom_rect(a.rect));
                        (tf.world_rect_to_screen(r), a.color)
                    })
                    .collect();
                let entities: Vec<_> = diagram
                    .entities
                    .values()
                    .filter(|e| {
                        !hidden_entities.contains(&e.id) && !hidden_schemas.contains(&e.schema)
                    })
                    .filter_map(|e| {
                        let r = cache
                            .card_rect(e.id)
                            .or_else(|| sqlly_diagram_scene::card_rect(diagram, e.id, drag))?;
                        Some((tf.world_rect_to_screen(r), selected_set.contains(&e.id)))
                    })
                    .collect();
                (areas, entities)
            });
            self.minimap_cache = Some(CachedMinimapWorld {
                key: cache_key,
                content,
                areas: Arc::from(areas),
                entities: Arc::from(entities),
            });
        }

        let Some(cached) = &self.minimap_cache else {
            return MinimapSnapshot::default();
        };
        let viewport = minimap_viewport_rect(
            &self.controller.camera,
            self.controller.viewport,
            cached.content,
            frame,
            MINIMAP_PADDING,
        );
        MinimapSnapshot {
            areas: Arc::clone(&cached.areas),
            entities: Arc::clone(&cached.entities),
            viewport,
        }
    }

    /// The viewport size in logical px.
    fn viewport_px(&self) -> (f64, f64) {
        (
            self.controller.viewport.w.to_f64(),
            self.controller.viewport.h.to_f64(),
        )
    }

    /// Mirrors the controller camera back into `PersonalView` (local view
    /// state — the only camera state the canvas persists).
    fn store_camera(&mut self, cx: &mut Context<Self>) {
        let camera = self.controller.camera;
        self.session.update(cx, |session, _| {
            session.view_mut().camera = sqlly_diagram_model::CameraState {
                pan: ModelPoint {
                    x: LogicalPx(camera.pan.x.raw()),
                    y: LogicalPx(camera.pan.y.raw()),
                },
                zoom: camera.zoom,
            };
        });
    }

    /// Mirrors the controller selection back into `PersonalView` and presence.
    fn store_selection(&mut self, cx: &mut Context<Self>) {
        let entities = self.controller.selection.clone();
        let relationships = self.controller.selected_relationships.clone();
        self.session.update(cx, |session, _| {
            session.stage_selection(entities.clone());
            session.view_mut().selected_relationships = relationships;
        });
    }

    // ---- staging & high-level canvas actions --------------------------------

    fn stage(
        &mut self,
        subject: Option<EntityId>,
        operations: Vec<engine::Operation>,
        cx: &mut Context<Self>,
    ) -> bool {
        let now = self.now_ms();
        let result = self.session.update(cx, |session, _| {
            commands::submit_staged(session, subject, operations, now)
        });
        self.emit_staged_result(result, cx)
    }

    fn emit_staged_result(
        &mut self,
        result: Result<StagedSubmission, commands::StageError>,
        cx: &mut Context<Self>,
    ) -> bool {
        match result {
            Ok(submission) => {
                cx.emit(CanvasEvent::Staged(submission));
                true
            }
            Err(error) => {
                let detail = error
                    .code()
                    .map(str::to_owned)
                    .unwrap_or_else(|| "stale-selection".to_owned());
                cx.emit(CanvasEvent::ActionFailed(fmt(
                    "diagram_studio.panels.io.action_failed",
                    &[("error", detail.as_str())],
                )));
                false
            }
        }
    }

    /// Runs deterministic auto-layout on the current optimistic document and
    /// stages the resulting positions as a single undoable `MoveEntities`
    /// batch.
    pub fn auto_layout(&mut self, mode: LayoutMode, cx: &mut Context<Self>) -> bool {
        let now = self.now_ms();
        let result = self.session.update(cx, |session, _| {
            commands::stage_auto_layout(session, mode, now)
        });
        match result {
            Ok(Some(submission)) => {
                cx.emit(CanvasEvent::Staged(submission));
                cx.notify();
                true
            }
            Ok(None) => false,
            Err(error) => {
                self.emit_staged_result(Err(error), cx);
                false
            }
        }
    }

    /// Duplicates the currently selected entities (+ internal relationships)
    /// with an offset and selects the new copies.
    pub fn duplicate_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let entities = self.controller.selection.clone();
        if entities.is_empty() {
            return false;
        }
        let now = self.now_ms();
        let result = self.session.update(cx, |session, _| {
            commands::stage_duplicate_entities(session, &entities, DUPLICATE_OFFSET, now)
        });
        if self.emit_staged_result(result, cx) {
            let next_sel = self.session.read(cx).view().selection.clone();
            self.controller.set_selection(next_sel, Vec::new());
            cx.emit(CanvasEvent::SelectionChanged);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn paste_copied(&mut self, cx: &mut Context<Self>) -> bool {
        if self.copied_entities.is_empty() {
            return false;
        }
        let source = self.copied_entities.clone();
        let now = self.now_ms();
        let result = self.session.update(cx, |session, _| {
            commands::stage_duplicate_entities(session, &source, DUPLICATE_OFFSET, now)
        });
        if self.emit_staged_result(result, cx) {
            let next_sel = self.session.read(cx).view().selection.clone();
            self.controller.set_selection(next_sel, Vec::new());
            cx.emit(CanvasEvent::SelectionChanged);
            cx.notify();
            true
        } else {
            false
        }
    }

    fn align_selection(&mut self, align: Align, cx: &mut Context<Self>) {
        let action = {
            let diagram = self.session.read(cx).optimistic();
            self.controller.align_selection(diagram, align)
        };
        if let Some(action) = action {
            self.apply_action(action, cx);
        }
    }

    fn distribute_selection(&mut self, axis: DistributeAxis, cx: &mut Context<Self>) {
        let action = {
            let diagram = self.session.read(cx).optimistic();
            self.controller.distribute_selection(diagram, axis)
        };
        if let Some(action) = action {
            self.apply_action(action, cx);
        }
    }

    fn group_selection_into_area(&mut self, cx: &mut Context<Self>) {
        let members = self.controller.selection.clone();
        if members.is_empty() {
            return;
        }
        let rect = {
            let diagram = self.session.read(cx).optimistic();
            let empty_drag = BTreeMap::new();
            let rects: Vec<GeoRect> = members
                .iter()
                .filter_map(|&id| sqlly_diagram_scene::card_rect(diagram, id, &empty_drag))
                .collect();
            let Some(bounds) = GeoRect::bounding_rect(rects) else {
                return;
            };
            ModelRect {
                origin: ModelPoint {
                    x: LogicalPx(bounds.origin.x.raw().saturating_sub(GROUP_AREA_PADDING_PX)),
                    y: LogicalPx(bounds.origin.y.raw().saturating_sub(GROUP_AREA_PADDING_PX)),
                },
                size: ModelSize {
                    w: LogicalPx(
                        bounds
                            .size
                            .w
                            .raw()
                            .saturating_add(GROUP_AREA_PADDING_PX * 2),
                    ),
                    h: LogicalPx(
                        bounds
                            .size
                            .h
                            .raw()
                            .saturating_add(GROUP_AREA_PADDING_PX * 2),
                    ),
                },
            }
        };
        let now = self.now_ms();
        let result = self.session.update(cx, |session, _| {
            commands::stage_add_area(session, members, rect, now)
        });
        if let Ok(submission) = &result
            && let Some(engine::Operation::SetArea(engine::AreaChange::Set(area))) =
                submission.operations.first()
        {
            self.controller.set_selected_areas(vec![area.id]);
            cx.emit(CanvasEvent::AnnotationSelected(Some(
                InspectorTarget::Area(area.id),
            )));
        }
        self.emit_staged_result(result, cx);
        cx.notify();
    }

    /// Applies a controller action: either a local-view update or a staged
    /// command.
    fn apply_action(&mut self, action: CanvasAction, cx: &mut Context<Self>) {
        match action {
            CanvasAction::Select {
                entities,
                relationships,
            } => {
                self.controller.set_full_selection(
                    entities.clone(),
                    relationships.clone(),
                    Vec::new(),
                    Vec::new(),
                );
                self.store_selection(cx);
                cx.emit(CanvasEvent::SelectionChanged);
            }
            CanvasAction::SelectAnnotations { notes, areas } => {
                self.controller.set_full_selection(
                    Vec::new(),
                    Vec::new(),
                    notes.clone(),
                    areas.clone(),
                );
                self.store_selection(cx);
                let target = notes
                    .last()
                    .copied()
                    .map(InspectorTarget::Note)
                    .or_else(|| areas.last().copied().map(InspectorTarget::Area));
                cx.emit(CanvasEvent::AnnotationSelected(target));
            }
            CanvasAction::MoveEntities { moves } => {
                let subject = (moves.len() == 1).then(|| moves[0].0);
                let operations = vec![engine::Operation::MoveEntities(
                    moves
                        .into_iter()
                        .map(|(entity, position)| engine::EntityPosition {
                            entity,
                            position: model_point(position),
                        })
                        .collect(),
                )];
                self.stage(subject, operations, cx);
            }
            CanvasAction::MoveNote { id, rect } => {
                let updated = self
                    .session
                    .read(cx)
                    .optimistic()
                    .notes
                    .get(&id)
                    .cloned()
                    .map(|mut note| {
                        note.rect = model_rect(rect);
                        note
                    });
                if let Some(note) = updated {
                    self.stage(
                        None,
                        vec![engine::Operation::SetNote(engine::NoteChange::Set(note))],
                        cx,
                    );
                }
            }
            CanvasAction::MoveArea {
                id,
                rect,
                moved_entities,
                moved_areas,
            } => {
                let mut operations = Vec::new();
                {
                    let diagram = self.session.read(cx).optimistic();
                    if let Some(mut root_area) = diagram.areas.get(&id).cloned() {
                        root_area.rect = model_rect(rect);
                        operations.push(engine::Operation::SetArea(engine::AreaChange::Set(
                            root_area,
                        )));
                    }
                    for (child_id, child_rect) in moved_areas {
                        if let Some(mut child) = diagram.areas.get(&child_id).cloned() {
                            child.rect = model_rect(child_rect);
                            operations
                                .push(engine::Operation::SetArea(engine::AreaChange::Set(child)));
                        }
                    }
                }
                if !moved_entities.is_empty() {
                    operations.push(engine::Operation::MoveEntities(
                        moved_entities
                            .into_iter()
                            .map(|(entity, position)| engine::EntityPosition {
                                entity,
                                position: model_point(position),
                            })
                            .collect(),
                    ));
                }
                if !operations.is_empty() {
                    self.stage(None, operations, cx);
                }
            }
            CanvasAction::ConnectPorts { source, target } => {
                // The line starts at the table that holds the foreign key, so
                // its end is the one parent row.
                let (kind, column_pairs, cardinality) = match (source.column, target.column) {
                    (Some(s), Some(t)) => (
                        RelationshipKind::ForeignKey,
                        vec![(s, t)],
                        Cardinality::ManyToOne,
                    ),
                    _ => (
                        RelationshipKind::Logical,
                        Vec::new(),
                        Cardinality::OneToMany,
                    ),
                };
                let relationship = Relationship {
                    id: RelationshipId::new(Uuid::new_v4()),
                    source_entity: source.entity,
                    target_entity: target.entity,
                    column_pairs,
                    kind,
                    cardinality,
                    on_delete: None,
                    on_update: None,
                    provenance: Provenance::UserCreated,
                    constraint_name: None,
                };
                self.stage(
                    Some(source.entity),
                    vec![engine::Operation::CreateRelationship(relationship)],
                    cx,
                );
            }
            CanvasAction::Resize { target, rect } => match target {
                ResizeTarget::Entity(entity) => {
                    let operations = vec![
                        engine::Operation::MoveEntities(vec![engine::EntityPosition {
                            entity,
                            position: model_point(rect.origin),
                        }]),
                        engine::Operation::SetPresentation(engine::PresentationChange::set_size(
                            entity,
                            model_size(rect.size),
                        )),
                    ];
                    self.stage(Some(entity), operations, cx);
                }
                ResizeTarget::Note(note_id) => {
                    let updated = self
                        .session
                        .read(cx)
                        .optimistic()
                        .notes
                        .get(&note_id)
                        .cloned()
                        .map(|mut note| {
                            note.rect = model_rect(rect);
                            note
                        });
                    if let Some(note) = updated {
                        self.stage(
                            None,
                            vec![engine::Operation::SetNote(engine::NoteChange::Set(note))],
                            cx,
                        );
                    }
                }
                ResizeTarget::Area(area_id) => {
                    let updated = self
                        .session
                        .read(cx)
                        .optimistic()
                        .areas
                        .get(&area_id)
                        .cloned()
                        .map(|mut area| {
                            area.rect = model_rect(rect);
                            area
                        });
                    if let Some(area) = updated {
                        self.stage(
                            None,
                            vec![engine::Operation::SetArea(engine::AreaChange::Set(area))],
                            cx,
                        );
                    }
                }
            },
            CanvasAction::SetEdgeWaypoints {
                relationship,
                waypoints,
            } => {
                let change = if waypoints.is_empty() {
                    engine::PresentationChange {
                        clear_edge_waypoints: vec![relationship],
                        ..engine::PresentationChange::default()
                    }
                } else {
                    let pts: Vec<ModelPoint> = waypoints.into_iter().map(model_point).collect();
                    engine::PresentationChange {
                        edge_waypoints: [(relationship, pts)].into_iter().collect(),
                        ..engine::PresentationChange::default()
                    }
                };
                self.stage(None, vec![engine::Operation::SetPresentation(change)], cx);
            }
            CanvasAction::DeleteSelection {
                entities,
                relationships,
            } => {
                let subject = entities.first().copied();
                let mut operations = Vec::new();
                for relationship in relationships {
                    operations.push(engine::Operation::DeleteRelationship(relationship));
                }
                for entity in entities {
                    operations.push(engine::Operation::DeleteEntity {
                        id: entity,
                        cascade: true,
                    });
                }
                if !operations.is_empty() {
                    self.stage(subject, operations, cx);
                }
            }
            CanvasAction::DeleteAnnotations { notes, areas } => {
                let mut operations = Vec::new();
                for note_id in notes {
                    operations.push(engine::Operation::SetNote(engine::NoteChange::Remove(
                        note_id,
                    )));
                }
                for area_id in areas {
                    operations.push(engine::Operation::SetArea(engine::AreaChange::Remove(
                        area_id,
                    )));
                }
                if !operations.is_empty() && self.stage(None, operations, cx) {
                    self.controller.set_selected_notes(Vec::new());
                    self.controller.set_selected_areas(Vec::new());
                    cx.emit(CanvasEvent::AnnotationSelected(None));
                }
            }
        }
        cx.notify();
    }

    /// Stages deletes for the current selection (entities, relationships, notes,
    /// AND areas).
    fn delete_selection(&mut self, cx: &mut Context<Self>) {
        let actions = self.controller.delete_selection();
        for action in actions {
            self.apply_action(action, cx);
        }
    }

    // ---- context menus ------------------------------------------------------

    fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            self.context_menu_dismiss = None;
            cx.notify();
        }
    }

    fn show_context_menu(
        &mut self,
        menu: gpui::Entity<PopupMenu>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let dismiss = cx.subscribe(&menu, |this, _menu, _: &DismissEvent, cx| {
            this.close_context_menu(cx);
        });
        self.context_menu = Some((menu, position));
        self.context_menu_dismiss = Some(dismiss);
        cx.notify();
    }

    fn on_right_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_context_menu(cx);
        window.focus(&self.focus, cx);
        let Some(local) = self.local_position(event.position) else {
            return;
        };
        let world = self.controller.world_at(local);
        let hit_entity = match self.controller.cache.hit_detailed(world) {
            Some(hit) => match hit.owner {
                HitOwner::Entity(entity) => Some(entity),
                _ => None,
            },
            None => None,
        };
        let this = cx.entity();
        let menu = if let Some(entity_id) = hit_entity {
            if !self.controller.selection.contains(&entity_id) {
                self.apply_action(
                    CanvasAction::Select {
                        entities: vec![entity_id],
                        relationships: Vec::new(),
                    },
                    cx,
                );
            }
            PopupMenu::build(window, cx, move |menu, _window, _cx| {
                let t1 = this.clone();
                let t2 = this.clone();
                let t3 = this.clone();
                let t4 = this.clone();
                menu.item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_duplicate"))
                        .on_click(move |_ev, _w, app| {
                            t1.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                c.duplicate_selection(cx);
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(sqlly_i18n::text(
                        "diagram_studio.canvas.menu_toggle_compact",
                    ))
                    .on_click(move |_ev, _w, app| {
                        t2.update(app, |c, cx| {
                            c.close_context_menu(cx);
                            let current = c
                                .session
                                .read(cx)
                                .optimistic()
                                .layout
                                .display_modes
                                .get(&entity_id)
                                .copied()
                                .unwrap_or(DisplayMode::Expanded);
                            let next = match current {
                                DisplayMode::Expanded => DisplayMode::Compact,
                                DisplayMode::Compact => DisplayMode::Expanded,
                            };
                            let now = c.now_ms();
                            let result = c.session.update(cx, |s, _| {
                                commands::stage_set_entity_display_mode(s, entity_id, next, now)
                            });
                            c.emit_staged_result(result, cx);
                            cx.notify();
                        });
                    }),
                )
                .item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_add_column"))
                        .on_click(move |_ev, _w, app| {
                            t3.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                let now = c.now_ms();
                                let result = c.session.update(cx, |s, _| {
                                    commands::stage_add_column(s, entity_id, now)
                                });
                                c.emit_staged_result(result, cx);
                                cx.notify();
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_delete"))
                        .on_click(move |_ev, _w, app| {
                            t4.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                c.delete_selection(cx);
                            });
                        }),
                )
            })
        } else {
            let spawn_origin = model_point(world);
            PopupMenu::build(window, cx, move |menu, _window, _cx| {
                let t1 = this.clone();
                let t2 = this.clone();
                let t3 = this.clone();
                let t4 = this.clone();
                let t5 = this.clone();
                menu.item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_new_table"))
                        .on_click(move |_ev, _w, app| {
                            t1.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                let now = c.now_ms();
                                let result = c.session.update(cx, |s, _| {
                                    commands::stage_new_entity_or_default_schema(s, now)
                                });
                                if c.emit_staged_result(result, cx) {
                                    let sel = c.session.read(cx).view().selection.clone();
                                    c.controller.set_selection(sel, Vec::new());
                                    cx.emit(CanvasEvent::SelectionChanged);
                                    cx.notify();
                                }
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_new_note"))
                        .on_click(move |_ev, _w, app| {
                            t2.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                let rect = ModelRect {
                                    origin: spawn_origin,
                                    size: DEFAULT_NOTE_SIZE,
                                };
                                let now = c.now_ms();
                                let result = c
                                    .session
                                    .update(cx, |s, _| commands::stage_add_note(s, rect, now));
                                if let Ok(sub) = &result
                                    && let Some(engine::Operation::SetNote(
                                        engine::NoteChange::Set(note),
                                    )) = sub.operations.first()
                                {
                                    c.controller.set_selected_notes(vec![note.id]);
                                    cx.emit(CanvasEvent::AnnotationSelected(Some(
                                        InspectorTarget::Note(note.id),
                                    )));
                                }
                                c.emit_staged_result(result, cx);
                                cx.notify();
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_new_area"))
                        .on_click(move |_ev, _w, app| {
                            t3.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                let rect = ModelRect {
                                    origin: spawn_origin,
                                    size: DEFAULT_AREA_SIZE,
                                };
                                let now = c.now_ms();
                                let result = c.session.update(cx, |s, _| {
                                    commands::stage_add_area(s, Vec::new(), rect, now)
                                });
                                if let Ok(sub) = &result
                                    && let Some(engine::Operation::SetArea(
                                        engine::AreaChange::Set(area),
                                    )) = sub.operations.first()
                                {
                                    c.controller.set_selected_areas(vec![area.id]);
                                    cx.emit(CanvasEvent::AnnotationSelected(Some(
                                        InspectorTarget::Area(area.id),
                                    )));
                                }
                                c.emit_staged_result(result, cx);
                                cx.notify();
                            });
                        }),
                )
                .separator()
                .item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_fit"))
                        .on_click(move |_ev, _w, app| {
                            t4.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                c.fit_to_content(cx);
                                cx.notify();
                            });
                        }),
                )
                .item(
                    PopupMenuItem::new(sqlly_i18n::text("diagram_studio.canvas.menu_auto_layout"))
                        .on_click(move |_ev, _w, app| {
                            t5.update(app, |c, cx| {
                                c.close_context_menu(cx);
                                c.auto_layout(LayoutMode::DependencyLayered, cx);
                            });
                        }),
                )
            })
        };
        self.show_context_menu(menu, event.position, cx);
    }

    // ---- pointer handling ---------------------------------------------------

    fn local_position(&self, position: gpui::Point<Pixels>) -> Option<ScreenPos> {
        let bounds = self.canvas_bounds.get()?;
        Some(ScreenPos::new(
            (f32::from(position.x) - f32::from(bounds.origin.x)) as f64,
            (f32::from(position.y) - f32::from(bounds.origin.y)) as f64,
        ))
    }

    fn minimap_local_position(&self, position: gpui::Point<Pixels>) -> Option<ScreenPos> {
        let bounds = self.minimap_bounds.get()?;
        Some(ScreenPos::new(
            (f32::from(position.x) - f32::from(bounds.origin.x)) as f64,
            (f32::from(position.y) - f32::from(bounds.origin.y)) as f64,
        ))
    }

    fn modifiers(mods: gpui::Modifiers) -> CanvasModifiers {
        CanvasModifiers {
            control: mods.control || mods.platform,
            shift: mods.shift,
            alt: mods.alt,
        }
    }

    fn pointer_button(button: MouseButton) -> Option<PointerButton> {
        match button {
            MouseButton::Left => Some(PointerButton::Primary),
            MouseButton::Middle => Some(PointerButton::Middle),
            MouseButton::Right => Some(PointerButton::Secondary),
            _ => None,
        }
    }

    fn on_down(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        let Some(local) = self.local_position(event.position) else {
            return;
        };
        let Some(button) = Self::pointer_button(event.button) else {
            return;
        };
        window.focus(&self.focus, cx);
        if self.relationship_mode && button == PointerButton::Primary {
            let world = self.controller.world_at(local);
            if let Some(hit) = self.controller.cache.hit_detailed(world)
                && let HitOwner::Entity(entity) = hit.owner
                && let Some(anchor) = self.controller.cache.card_anchor(entity, Side::Right)
            {
                self.controller.drag = DragState::Connect { from: anchor };
                self.controller.connect = Some((anchor, world));
                self.bump_drag_revision();
                cx.notify();
                return;
            }
        }
        let mods = Self::modifiers(event.modifiers);
        let action = {
            let session = self.session.read(cx);
            let diagram = session.optimistic();
            self.controller
                .cache
                .set_doc_generation(diagram.id, session.optimistic_generation());
            self.controller.press(local, button, mods, diagram)
        };
        self.bump_drag_revision();
        if let Some(action) = action {
            self.apply_action(action, cx);
        } else {
            cx.notify();
        }
    }

    /// Idle hover movement (bubble phase only, when no drag is active).
    /// Checks bounds first, skips `filters.clone()`, avoids presence traffic
    /// when local-only, and notifies GPUI ONLY when hover or an action changed.
    fn on_move_hover(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(bounds) = self.canvas_bounds.get() else {
            return;
        };
        if !bounds.contains(&event.position) {
            return;
        }
        let local = ScreenPos::new(
            (f32::from(event.position.x) - f32::from(bounds.origin.x)) as f64,
            (f32::from(event.position.y) - f32::from(bounds.origin.y)) as f64,
        );

        let has_remote_peers = !self.session.read(cx).remote_presence().all().is_empty();
        if has_remote_peers {
            let now = self.now_ms();
            let world = self.controller.world_at(local);
            self.session.update(cx, |session, _| {
                let due = session.stage_cursor(
                    ModelPoint {
                        x: LogicalPx(world.x.raw()),
                        y: LogicalPx(world.y.raw()),
                    },
                    true,
                );
                if due {
                    session.flush_presence(now);
                }
            });
        }

        let prev_hover = self.controller.hover;
        let action = {
            let session = self.session.read(cx);
            let filters = &session.view().filters;
            let diagram = session.optimistic();
            self.controller
                .cache
                .set_doc_generation(diagram.id, session.optimistic_generation());
            self.controller.move_pointer(local, diagram, filters)
        };
        if let Some(action) = action {
            self.apply_action(action, cx);
        } else if self.controller.hover != prev_hover {
            cx.notify();
        }
    }

    /// Active drag movement (capture phase only, when `self.is_dragging()`).
    fn on_move_drag(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if self.minimap_dragging {
            if let Some(local) = self.minimap_local_position(event.position) {
                self.minimap_click(local, cx);
            }
            return;
        }
        let Some(local) = self.local_position(event.position) else {
            return;
        };

        let action = {
            let session = self.session.read(cx);
            let filters = &session.view().filters;
            let diagram = session.optimistic();
            self.controller
                .cache
                .set_doc_generation(diagram.id, session.optimistic_generation());
            self.controller.move_pointer(local, diagram, filters)
        };
        self.bump_drag_revision();

        let has_remote_peers = !self.session.read(cx).remote_presence().all().is_empty();
        if has_remote_peers {
            let now = self.now_ms();
            let world = self.controller.world_at(local);
            let preview = self
                .controller
                .drag_positions
                .iter()
                .next()
                .map(|(entity, position)| engine::EntityPosition {
                    entity: *entity,
                    position: ModelPoint {
                        x: LogicalPx(position.x.raw()),
                        y: LogicalPx(position.y.raw()),
                    },
                });
            if preview.is_some() {
                self.drag_preview_staged = true;
            }
            self.session.update(cx, |session, _| {
                if let Some(preview) = preview {
                    session.stage_drag_preview(Some(preview));
                }
                let due = session.stage_cursor(
                    ModelPoint {
                        x: LogicalPx(world.x.raw()),
                        y: LogicalPx(world.y.raw()),
                    },
                    true,
                );
                if due {
                    session.flush_presence(now);
                }
            });
        }

        if let Some(action) = action {
            self.apply_action(action, cx);
        } else {
            cx.notify();
        }
    }

    fn on_up(&mut self, event: &MouseUpEvent, cx: &mut Context<Self>) {
        if self.minimap_dragging {
            self.minimap_dragging = false;
            return;
        }
        let Some(local) = self.local_position(event.position) else {
            return;
        };
        let button = Self::pointer_button(event.button);
        let dragging = !matches!(self.controller.drag, sqlly_diagram_scene::DragState::None);
        if !dragging || !matches!(button, Some(PointerButton::Primary | PointerButton::Middle)) {
            return;
        }
        if self.drag_preview_staged {
            self.drag_preview_staged = false;
            self.session
                .update(cx, |session, _| session.stage_drag_preview(None));
        }
        let action = {
            let session = self.session.read(cx);
            let filters = &session.view().filters;
            let diagram = session.optimistic();
            self.controller
                .cache
                .set_doc_generation(diagram.id, session.optimistic_generation());
            self.controller.release(local, diagram, filters)
        };
        self.bump_drag_revision();
        if let Some(action) = action {
            self.apply_action(action, cx);
        } else {
            cx.notify();
        }
    }

    fn on_scroll(&mut self, event: &ScrollEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(local) = self.local_position(event.position) else {
            return;
        };
        let delta = event.delta.pixel_delta(px(WHEEL_PAN_SPEED as f32));
        let (dx, dy) = (f32::from(delta.x) as f64, f32::from(delta.y) as f64);
        if event.modifiers.secondary(cx) || event.modifiers.control {
            self.zoom_at(local, 1.0 + dy / ZOOM_WHEEL_DIVISOR, cx);
        } else {
            self.controller.pan_by_screen(dx, dy);
            self.store_camera(cx);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn on_pinch(&mut self, event: &PinchEvent, cx: &mut Context<Self>) {
        let Some(local) = self.local_position(event.position) else {
            return;
        };
        self.zoom_at(local, 1.0 + f64::from(event.delta), cx);
        cx.stop_propagation();
    }

    fn on_key_down(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus.is_focused(window) {
            return;
        }
        let secondary = event.keystroke.modifiers.secondary(cx);
        let shift = event.keystroke.modifiers.shift;
        if secondary {
            match event.keystroke.key.as_str() {
                "a" => {
                    let action = {
                        let session = self.session.read(cx);
                        let filters = &session.view().filters;
                        let diagram = session.optimistic();
                        self.controller.select_all_visible(diagram, filters)
                    };
                    if let Some(CanvasAction::Select {
                        entities,
                        relationships,
                    }) = action
                    {
                        self.session.update(cx, |session, _| {
                            session.stage_selection(entities);
                            session.view_mut().selected_relationships = relationships;
                        });
                        cx.emit(CanvasEvent::SelectionChanged);
                        cx.notify();
                    }
                    return;
                }
                "d" => {
                    self.duplicate_selection(cx);
                    return;
                }
                "c" => {
                    if !self.controller.selection.is_empty() {
                        self.copied_entities = self.controller.selection.clone();
                    }
                    return;
                }
                "v" => {
                    self.paste_copied(cx);
                    return;
                }
                _ => {}
            }
        }
        match event.keystroke.key.as_str() {
            "escape" => {
                let mut changed = false;
                if self.context_menu.is_some() {
                    self.close_context_menu(cx);
                    changed = true;
                }
                if self.controller.cancel() {
                    self.bump_drag_revision();
                    if self.drag_preview_staged {
                        self.drag_preview_staged = false;
                        self.session
                            .update(cx, |session, _| session.stage_drag_preview(None));
                    }
                    changed = true;
                }
                if self.relationship_mode {
                    self.relationship_mode = false;
                    cx.emit(CanvasEvent::RelationshipModeChanged(false));
                    changed = true;
                }
                if changed {
                    cx.notify();
                }
            }
            "delete" | "backspace" => self.delete_selection(cx),
            "left" | "right" | "up" | "down" => {
                let step = if shift {
                    NUDGE_STEP_PX * 4
                } else {
                    NUDGE_STEP_PX
                } * UNITS_PER_PIXEL;
                let (dx, dy) = match event.keystroke.key.as_str() {
                    "left" => (Fixed::from_raw(-step), Fixed::ZERO),
                    "right" => (Fixed::from_raw(step), Fixed::ZERO),
                    "up" => (Fixed::ZERO, Fixed::from_raw(-step)),
                    "down" => (Fixed::ZERO, Fixed::from_raw(step)),
                    _ => (Fixed::ZERO, Fixed::ZERO),
                };
                let action = {
                    let diagram = self.session.read(cx).optimistic();
                    self.controller.nudge_selection(diagram, dx, dy)
                };
                if let Some(action) = action {
                    self.apply_action(action, cx);
                }
            }
            "=" | "+" => self.zoom_step(ZOOM_STEP, cx),
            "-" | "_" => self.zoom_step(1.0 / ZOOM_STEP, cx),
            "0" => self.reset_zoom(cx),
            "f" => self.fit_to_content(cx),
            _ => {}
        }
    }

    // ---- frame & presence ---------------------------------------------------

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    fn remote_cursors(&self, cx: &Context<Self>) -> Vec<RemoteCursor> {
        self.session
            .read(cx)
            .remote_presence()
            .all()
            .iter()
            .filter_map(|(session_id, presence)| {
                let cursor = presence.cursor()?;
                Some(RemoteCursor {
                    position: GeoPoint::new(
                        Fixed::from_raw(cursor.x.0),
                        Fixed::from_raw(cursor.y.0),
                    ),
                    color: rgba8(presence_color(*session_id)),
                    label: presence.display_name.clone(),
                })
            })
            .collect()
    }

    fn remote_selections(&self, cx: &Context<Self>) -> Vec<RemoteSelection> {
        self.session
            .read(cx)
            .remote_presence()
            .all()
            .iter()
            .filter_map(|(session_id, presence)| {
                let entities: Vec<EntityId> = presence
                    .presence
                    .selection
                    .iter()
                    .filter_map(|bytes| Uuid::from_slice(bytes).ok().map(EntityId::new))
                    .collect();
                if entities.is_empty() {
                    return None;
                }
                Some(RemoteSelection {
                    color: rgba8(presence_color(*session_id)),
                    entities,
                })
            })
            .collect()
    }

    fn remote_drags(&self, cx: &Context<Self>) -> Vec<RemoteDrag> {
        self.session
            .read(cx)
            .remote_presence()
            .all()
            .iter()
            .filter_map(|(session_id, presence)| {
                let drag = presence.presence.drag_preview.as_ref()?;
                let entity = Uuid::from_slice(&drag.entity_id).ok().map(EntityId::new)?;
                let pos = drag.position.as_ref()?;
                Some(RemoteDrag {
                    color: rgba8(presence_color(*session_id)),
                    label: presence.display_name.clone(),
                    entity,
                    position: GeoPoint::new(Fixed::from_raw(pos.x), Fixed::from_raw(pos.y)),
                })
            })
            .collect()
    }

    fn connect_target(&self) -> Option<EntityId> {
        match self.controller.hover {
            Some(HitOwner::Port(entity, _)) | Some(HitOwner::CardPort(entity, _)) => Some(entity),
            _ => None,
        }
    }

    fn render_selection_bar(
        &self,
        theme_colors: &ThemeColors,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let can_distribute = self.controller.selection.len() >= 3;
        div()
            .id("diagram-canvas-selection-bar")
            .absolute()
            .top(px(12.0))
            .left(px(12.0))
            .right(px(12.0))
            .flex()
            .flex_row()
            .justify_center()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(2.0))
                    .px(px(6.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .bg(theme_colors.background.opacity(0.92))
                    .border_1()
                    .border_color(theme_colors.border)
                    .child(
                        Button::new("sel-align-left")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.align_left"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.align_selection(Align::Left, cx);
                            })),
                    )
                    .child(
                        Button::new("sel-align-center")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.align_center"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.align_selection(Align::HCenter, cx);
                            })),
                    )
                    .child(
                        Button::new("sel-align-top")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.align_top"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.align_selection(Align::Top, cx);
                            })),
                    )
                    .child(
                        Button::new("sel-align-middle")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.align_middle"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.align_selection(Align::VCenter, cx);
                            })),
                    )
                    .child(
                        Button::new("sel-dist-h")
                            .xsmall()
                            .ghost()
                            .disabled(!can_distribute)
                            .label(sqlly_i18n::text("diagram_studio.canvas.distribute_h"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.distribute_selection(DistributeAxis::Horizontal, cx);
                            })),
                    )
                    .child(
                        Button::new("sel-dist-v")
                            .xsmall()
                            .ghost()
                            .disabled(!can_distribute)
                            .label(sqlly_i18n::text("diagram_studio.canvas.distribute_v"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.distribute_selection(DistributeAxis::Vertical, cx);
                            })),
                    )
                    .child(
                        Button::new("sel-group-area")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.group_into_area"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.group_selection_into_area(cx);
                            })),
                    )
                    .child(
                        Button::new("sel-duplicate")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.duplicate"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.duplicate_selection(cx);
                            })),
                    )
                    .child(
                        Button::new("sel-delete")
                            .xsmall()
                            .ghost()
                            .label(sqlly_i18n::text("diagram_studio.canvas.delete"))
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.delete_selection(cx);
                            })),
                    ),
            )
            .into_any_element()
    }

    fn render_minimap(
        &mut self,
        optimistic_generation: u64,
        selection_hash: u64,
        filters_hash: u64,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let snapshot =
            self.build_minimap_snapshot(optimistic_generation, selection_hash, filters_hash, cx);
        let bounds_entity = cx.entity();
        div()
            .id("diagram-canvas-minimap")
            .absolute()
            .bottom(px(12.0))
            .right(px(12.0))
            .w(px(MINIMAP_WIDTH as f32))
            .h(px(MINIMAP_HEIGHT as f32))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, _w, cx| {
                    this.minimap_dragging = true;
                    if let Some(local) = this.minimap_local_position(ev.position) {
                        this.minimap_click(local, cx);
                    }
                    cx.stop_propagation();
                }),
            )
            .child(
                gpui::canvas(
                    move |bounds, _window, cx| {
                        bounds_entity.read(cx).minimap_bounds.set(Some(bounds));
                        snapshot
                    },
                    move |bounds, snapshot, window, cx| {
                        paint_minimap(&snapshot, bounds, window, cx);
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    fn zoom_percent_label(&mut self) -> SharedString {
        let pct = (self.zoom() * 100.0).round() as i64;
        let lang = sqlly_i18n::current_language();
        if let Some((cached_pct, cached_lang, cached_label)) = &self.zoom_label_cache
            && *cached_pct == pct
            && *cached_lang == lang
        {
            return cached_label.clone();
        }
        let formatted =
            sqlly_i18n::format_with("diagram_studio.canvas.zoom_percent", &[("percent", pct)])
                .unwrap_or_else(|_| format!("{pct}%"));
        let shared = SharedString::from(formatted);
        self.zoom_label_cache = Some((pct, lang, shared.clone()));
        shared
    }

    fn selection_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.controller.selection.hash(&mut h);
        self.controller.selected_relationships.hash(&mut h);
        self.controller.selected_areas.hash(&mut h);
        self.controller.selected_notes.hash(&mut h);
        h.finish()
    }

    fn visibility_hash(&self) -> u64 {
        let mut h = DefaultHasher::new();
        self.controller.visibility.kinds.hash(&mut h);
        self.controller.visibility.locked.hash(&mut h);
        if let Some(nb) = &self.controller.visibility.neighborhood {
            1u8.hash(&mut h);
            nb.seeds.hash(&mut h);
            nb.depth.hash(&mut h);
        } else {
            0u8.hash(&mut h);
        }
        h.finish()
    }
}

fn filters_hash(filters: &sqlly_diagram_model::ViewFilters) -> u64 {
    let mut h = DefaultHasher::new();
    filters.hide_relationships.hash(&mut h);
    filters.hidden_schemas.hash(&mut h);
    filters.hidden_areas.hash(&mut h);
    filters.hidden_entities.hash(&mut h);
    h.finish()
}

fn presence_hash(
    entries: &[(
        sqlly_diagram_model::SessionId,
        sqlly_diagram_client::presence::RemotePresence,
    )],
) -> u64 {
    if entries.is_empty() {
        return 0;
    }
    let mut h = DefaultHasher::new();
    entries.len().hash(&mut h);
    for (sid, entry) in entries {
        sid.hash(&mut h);
        entry.presence.sequence.hash(&mut h);
        entry.display_name.hash(&mut h);
    }
    h.finish()
}

/// Converts a geometry point into a model point (1:1 raw fixed-point units).
fn model_point(point: GeoPoint) -> ModelPoint {
    ModelPoint {
        x: LogicalPx(point.x.raw()),
        y: LogicalPx(point.y.raw()),
    }
}

/// Converts a geometry size into a model size (1:1 raw fixed-point units).
fn model_size(size: GeoSize) -> ModelSize {
    ModelSize {
        w: LogicalPx(size.w.raw()),
        h: LogicalPx(size.h.raw()),
    }
}

/// Converts a geometry rect into a model rect (1:1 raw fixed-point units).
fn model_rect(rect: GeoRect) -> ModelRect {
    ModelRect {
        origin: model_point(rect.origin),
        size: model_size(rect.size),
    }
}

/// Converts a packed 0xRRGGBBAA presence color to `Rgba8`.
fn rgba8(packed: u32) -> Rgba8 {
    Rgba8::new(
        ((packed >> 24) & 0xFF) as u8,
        ((packed >> 16) & 0xFF) as u8,
        ((packed >> 8) & 0xFF) as u8,
        (packed & 0xFF) as u8,
    )
}

impl Render for DiagramCanvas {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl gpui::IntoElement {
        match self.canvas_bounds.get() {
            Some(bounds) => {
                self.controller.viewport = GeoSize::new(
                    Fixed::from_f64(f32::from(bounds.size.width) as f64).unwrap_or(Fixed::ONE),
                    Fixed::from_f64(f32::from(bounds.size.height) as f64).unwrap_or(Fixed::ONE),
                );
                if self.pending_fit && bounds.size.width > px(1.0) && bounds.size.height > px(1.0) {
                    self.pending_fit = false;
                    self.fit_to_content(cx);
                }
            }
            None => {
                self.controller.viewport = GeoSize::new(
                    Fixed::from_f64(NOMINAL_VIEWPORT.0).unwrap_or(Fixed::ONE),
                    Fixed::from_f64(NOMINAL_VIEWPORT.1).unwrap_or(Fixed::ONE),
                );
            }
        }

        let (show_minimap, diagram_id, opt_gen, flt_hash, pres_hash) = {
            let session_read = self.session.read(cx);
            let personal = session_read.view();
            (
                personal.show_minimap,
                session_read.diagram_id(),
                session_read.optimistic_generation(),
                filters_hash(&personal.filters),
                presence_hash(session_read.remote_presence().all()),
            )
        };
        let sel_hash = self.selection_hash();
        let vis_hash = self.visibility_hash();

        let cache_key = SceneCacheKey {
            diagram_id,
            optimistic_generation: opt_gen,
            pan_x: self.controller.camera.pan.x.raw(),
            pan_y: self.controller.camera.pan.y.raw(),
            zoom_bits: self.controller.camera.zoom.to_bits(),
            viewport_w: self.controller.viewport.w.raw(),
            viewport_h: self.controller.viewport.h.raw(),
            filters_hash: flt_hash,
            selection_hash: sel_hash,
            hover: self.controller.hover,
            drag_revision: self.drag_revision,
            presence_hash: pres_hash,
            visibility_hash: vis_hash,
        };

        let paint_list = if self.scene_cache_key == Some(cache_key) {
            Arc::clone(&self.last_build)
        } else {
            // Keep live drag previews synchronized for entities, notes, and areas
            // only when rebuilding the scene.
            if self.controller.drag_positions.is_empty() {
                if !self.controller.preview.positions.is_empty() {
                    self.controller.preview.positions.clear();
                }
            } else {
                self.controller.preview.positions = self.controller.drag_positions.clone();
            }
            if self.controller.drag_note_rects.is_empty() {
                if !self.controller.preview.notes.is_empty() {
                    self.controller.preview.notes.clear();
                }
            } else {
                self.controller.preview.notes = self.controller.drag_note_rects.clone();
            }
            if self.controller.drag_area_rects.is_empty() {
                if !self.controller.preview.areas.is_empty() {
                    self.controller.preview.areas.clear();
                }
            } else {
                self.controller.preview.areas = self.controller.drag_area_rects.clone();
            }

            let built = {
                let (remote_selections, remote_drags, cursors) = if pres_hash == 0 {
                    (Vec::new(), Vec::new(), Vec::new())
                } else {
                    (
                        self.remote_selections(cx),
                        self.remote_drags(cx),
                        self.remote_cursors(cx),
                    )
                };
                let session_read = self.session.read(cx);
                let personal = session_read.view();
                let diagram = session_read.optimistic();
                let view = SceneView {
                    selection: &self.controller.selection,
                    selected_relationships: &self.controller.selected_relationships,
                    hover: self.controller.hover,
                    drag_positions: &self.controller.drag_positions,
                    marquee: self.controller.marquee,
                    connect: self.controller.connect,
                    connect_target: self.connect_target(),
                    cursors,
                    filters: &personal.filters,
                };
                let options = SceneOptions {
                    visibility: &self.controller.visibility,
                    selected_areas: &self.controller.selected_areas,
                    selected_notes: &self.controller.selected_notes,
                    preview: &self.controller.preview,
                    handles: &self.controller.handles,
                    snap_guides: &self.controller.snap_guides,
                    remote_selections: &remote_selections,
                    remote_drags: &remote_drags,
                };
                self.controller
                    .cache
                    .set_doc_generation(diagram.id, opt_gen);
                build_scene_with_options(
                    diagram,
                    &self.controller.camera,
                    self.controller.viewport,
                    view,
                    &options,
                    &mut self.controller.cache,
                )
            };
            let shared = Arc::new(built);
            self.last_build = Arc::clone(&shared);
            self.scene_cache_key = Some(cache_key);
            self.last_synced_generation = Some(opt_gen);
            shared
        };

        let canvas_empty = paint_list.cards.is_empty()
            && paint_list.notes.is_empty()
            && paint_list.areas.is_empty();

        let bounds_entity = cx.entity();
        let paint_entity = cx.entity();
        let text_cache = Arc::clone(&self.text_cache);
        let marks = self.marks.clone();
        let surface = div().size_full().child(
            gpui::canvas(
                move |bounds, _window, cx| {
                    let needs_fit = bounds_entity.read(cx).pending_fit
                        && bounds.size.width > px(1.0)
                        && bounds.size.height > px(1.0);
                    bounds_entity.read(cx).canvas_bounds.set(Some(bounds));
                    if needs_fit {
                        let entity = bounds_entity.clone();
                        cx.defer(move |cx| {
                            entity.update(cx, |canvas, cx| {
                                if canvas.pending_fit {
                                    canvas.pending_fit = false;
                                    canvas.fit_to_content(cx);
                                    cx.notify();
                                }
                            });
                        });
                    }
                    paint_list
                },
                move |bounds, paint_list, window, cx| {
                    let mv = paint_entity.clone();
                    window.on_mouse_event(move |event: &MouseMoveEvent, phase, _window, cx| {
                        if phase == gpui::DispatchPhase::Capture && mv.read(cx).is_dragging() {
                            mv.update(cx, |canvas, cx| canvas.on_move_drag(event, cx));
                        }
                    });
                    let up = paint_entity.clone();
                    window.on_mouse_event(move |event: &MouseUpEvent, phase, _window, cx| {
                        if phase == gpui::DispatchPhase::Capture
                            && matches!(event.button, MouseButton::Left | MouseButton::Middle)
                            && up.read(cx).is_dragging()
                        {
                            up.update(cx, |canvas, cx| canvas.on_up(event, cx));
                        }
                    });
                    if let Ok(mut cache) = text_cache.lock() {
                        paint_draw_list(&paint_list, bounds, &mut cache, window, cx);
                    }
                    if let Some(marks) = &marks {
                        marks::paint_marks(marks, &paint_list, bounds, window, cx);
                    }
                },
            )
            .size_full(),
        );

        let theme_colors = ThemeColors::of(cx);
        let zoom_pct = self.zoom_percent_label();

        let mut root = div()
            .id("diagram-canvas")
            .relative()
            .size_full()
            .overflow_hidden()
            .track_focus(&self.focus)
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_down))
            .on_mouse_down(MouseButton::Middle, cx.listener(Self::on_down))
            .on_mouse_down(MouseButton::Right, cx.listener(Self::on_right_down))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                if !this.is_dragging() {
                    this.on_move_hover(event, cx);
                }
            }))
            .on_scroll(cx.listener(|this, event: &ScrollEvent, window, cx| {
                this.on_scroll(event, window, cx)
            }))
            .on_pinch(cx.listener(|this, event: &PinchEvent, _window, cx| this.on_pinch(event, cx)))
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                this.on_key_down(event, window, cx)
            }))
            .child(surface);

        if canvas_empty {
            root = root.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .text_size(px(13.0))
                            .text_color(theme_colors.foreground.opacity(0.6))
                            .child(sqlly_i18n::text("diagram_studio.canvas.empty_hint")),
                    ),
            );
        }

        if self.controller.selection.len() >= 2 {
            root = root.child(self.render_selection_bar(&theme_colors, cx));
        }

        if show_minimap && !canvas_empty {
            root = root.child(self.render_minimap(opt_gen, sel_hash, flt_hash, cx));
        }

        if let Some(marks) = self.marks.clone() {
            root = root.child(self.render_marks_legend(&marks, cx));
        }

        let fit_label = sqlly_i18n::text("diagram_studio.canvas.fit_to_content");
        root = root.child(
            div()
                .absolute()
                .bottom(px(12.0))
                .left(px(12.0))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.0))
                .px(px(6.0))
                .py(px(3.0))
                .rounded(px(6.0))
                .bg(theme_colors.background.opacity(0.85))
                .border_1()
                .border_color(theme_colors.border)
                .child(
                    Button::new("diagram-canvas-zoom-out")
                        .small()
                        .ghost()
                        .label("-")
                        .tooltip(sqlly_i18n::text("diagram_studio.canvas.zoom_out"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.zoom_step(1.0 / ZOOM_STEP, cx);
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .px(px(4.0))
                        .text_size(px(11.0))
                        .text_color(theme_colors.foreground)
                        .child(zoom_pct),
                )
                .child(
                    Button::new("diagram-canvas-zoom-in")
                        .small()
                        .ghost()
                        .label("+")
                        .tooltip(sqlly_i18n::text("diagram_studio.canvas.zoom_in"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.zoom_step(ZOOM_STEP, cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("diagram-canvas-fit")
                        .small()
                        .ghost()
                        .label(fit_label.clone())
                        .tooltip(fit_label)
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.fit_to_content(cx);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new("diagram-canvas-minimap-toggle")
                        .small()
                        .ghost()
                        .icon(IconName::Map)
                        .selected(show_minimap)
                        .tooltip(sqlly_i18n::text("diagram_studio.canvas.toggle_minimap"))
                        .on_click(cx.listener(|this, _: &ClickEvent, _window, cx| {
                            this.toggle_minimap(cx);
                        })),
                ),
        );

        if let Some((menu, position)) = self.context_menu.clone() {
            root = root.child(
                deferred(
                    anchored()
                        .position(point(position.x, position.y))
                        .child(div().occlude().child(menu)),
                )
                .with_priority(3),
            );
        }

        root
    }
}

struct ThemeColors {
    background: gpui::Hsla,
    border: gpui::Hsla,
    foreground: gpui::Hsla,
}

impl ThemeColors {
    fn of(cx: &App) -> Self {
        let theme = cx.theme();
        ThemeColors {
            background: theme.background,
            border: theme.border,
            foreground: theme.foreground,
        }
    }
}
