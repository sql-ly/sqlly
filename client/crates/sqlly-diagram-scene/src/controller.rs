//! Renderer-neutral interaction controller: routes pointer input through the
//! geometry crate's hit priority (field ports > cards > edges > background)
//! and reduces drags to abstract [`CanvasAction`]s.
//!
//! The host (GPUI canvas, browser harness) translates platform events into
//! [`SceneController::press`] / [`move_pointer`](SceneController::move_pointer)
//! / [`release`](SceneController::release) / [`cancel`](SceneController::cancel)
//! calls, applies returned [`CanvasAction`]s through its `DiagramSession`
//! (the UI never mutates canonical state, Spec §1), and reads the controller's
//! preview fields (`drag_positions`, `connect`, `marquee`) for the next
//! [`crate::build_scene`] frame.
//!
//! The controller owns the [`Camera`] because pan/zoom are interactions; the
//! camera value is local view state the host mirrors into `PersonalView`.

use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

use sqlly_diagram_geometry::route::Side;
use sqlly_diagram_geometry::spatial::{Region, RegionHandle, RegionKind};
use sqlly_diagram_geometry::{Camera, Fixed, Point, Rect, ScreenPos, Size, hit_test, hits_in_rect};
use sqlly_diagram_model::{AreaId, ColumnId, EntityId, NoteId, RelationshipId, ViewFilters};

use crate::arrange::{
    Align, DistributeAxis, ResizeHandle, SnapGuide, SnapIndex, SnapOptions, align_moves,
    distribute_moves, resize_rect,
};
use crate::hash::{FastMap, FastSet};
use crate::scene::{
    DragPreview, HEADER_HEIGHT, MIN_CARD_WIDTH, SceneCache, SceneOptions, card_rect, geom_rect,
};
use crate::visibility::{VisibilityOptions, effective_visibility};

/// Which pointer button an interaction uses.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PointerButton {
    /// Left / primary: select, drag, marquee, connect.
    Primary,
    /// Middle: pan (Spec §9 camera).
    Middle,
    /// Right: context menus (host-owned; the controller ignores it).
    Secondary,
}

/// Modifier keys, decoupled from any platform event type.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct CanvasModifiers {
    /// Ctrl / Cmd.
    pub control: bool,
    /// Shift.
    pub shift: bool,
    /// Alt.
    pub alt: bool,
}

/// A column port or collapsed-card side anchor an edge can start or end at.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PortAnchor {
    /// Owning entity.
    pub entity: EntityId,
    /// Owning column; `None` for a collapsed card's side anchor.
    pub column: Option<ColumnId>,
    /// World position of the port.
    pub position: Point,
    /// Card side the port faces.
    pub side: Side,
}

/// Which frame a resize handle adjusts.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum ResizeTarget {
    /// An entity card.
    Entity(EntityId),
    /// A note box.
    Note(NoteId),
    /// An area region.
    Area(AreaId),
}

/// One interactive handle drawn above the selection (resize grip or edge
/// waypoint control).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
pub enum HandleId {
    /// One of the eight resize grips on an entity, note or area frame.
    Resize {
        /// Which object the grip resizes.
        target: ResizeTarget,
        /// Which corner or edge midpoint.
        handle: ResizeHandle,
    },
    /// An existing manual waypoint on a relationship edge.
    Waypoint {
        /// The relationship owning the waypoint.
        relationship: RelationshipId,
        /// Zero-based index into the relationship's manual waypoints.
        index: usize,
    },
    /// A midpoint grip on an edge segment that inserts a new waypoint when
    /// dragged.
    WaypointInsert {
        /// The relationship whose route segment carries the grip.
        relationship: RelationshipId,
        /// Zero-based segment index in the current routed polyline.
        segment: usize,
    },
}

/// What a drag is currently doing.
#[derive(Clone, Debug, Default, PartialEq)]
pub enum DragState {
    /// No active drag.
    #[default]
    None,
    /// Panning: the last viewport position, for screen-space deltas.
    Pan {
        /// The pointer's previous viewport position.
        last_screen: ScreenPos,
    },
    /// Rubber-band selection from a world point.
    Marquee {
        /// Anchor corner.
        origin: Point,
    },
    /// Moving the selection: where the drag started and each selected
    /// entity's position at drag start.
    Move {
        /// World point the drag started at.
        origin: Point,
        /// Selection positions at drag start.
        originals: BTreeMap<EntityId, Point>,
    },
    /// Moving a note box: where the drag started and the note's original rect.
    MoveNote {
        /// The note being dragged.
        id: NoteId,
        /// World point the drag started at.
        origin: Point,
        /// Note rect at drag start.
        original: Rect,
    },
    /// Moving an area together with its nested descendant areas and unlocked
    /// member entities atomically.
    MoveArea {
        /// The dragged root area.
        id: AreaId,
        /// World point the drag started at.
        origin: Point,
        /// Root area rect at drag start.
        original: Rect,
        /// Descendant area rects at drag start (excludes `id`).
        original_areas: BTreeMap<AreaId, Rect>,
        /// Unlocked member entity positions (root + descendant areas) at drag start.
        original_entities: BTreeMap<EntityId, Point>,
    },
    /// Dragging a relationship from `from`; the far end follows the pointer.
    Connect {
        /// The port the drag started from.
        from: PortAnchor,
    },
    /// Resizing an entity card, note or area from one of its grips.
    Resize {
        /// Which frame is being resized.
        target: ResizeTarget,
        /// Which grip is held.
        handle: ResizeHandle,
        /// The frame's world rect at drag start.
        original: Rect,
    },
    /// Dragging a manual waypoint (existing or newly inserted) on an edge.
    Waypoint {
        /// The relationship whose waypoints are being edited.
        relationship: RelationshipId,
        /// Index of the waypoint being dragged inside the working list.
        index: usize,
        /// The relationship's waypoints at drag start (before any insertion).
        original: Vec<Point>,
    },
}

/// An abstract edit the host stages through its session.
///
/// The controller cannot build records itself (no RNG — IDs come from the
/// host), so connects carry intent, not a `Relationship`.
#[derive(Clone, Debug, PartialEq)]
pub enum CanvasAction {
    /// Replace the selection (both lists, in pick order).
    Select {
        /// Entities to select.
        entities: Vec<EntityId>,
        /// Relationships to select.
        relationships: Vec<RelationshipId>,
    },
    /// Commit the drag: final world position per moved entity.
    MoveEntities {
        /// One `(entity, final position)` per moved entity.
        moves: Vec<(EntityId, Point)>,
    },
    /// Commit a port-to-port connection drag.
    ConnectPorts {
        /// Where the drag started.
        source: PortAnchor,
        /// Where it dropped.
        target: PortAnchor,
    },
    /// Commit a resize handle drag on an entity card, note or area.
    Resize {
        /// Which frame was resized.
        target: ResizeTarget,
        /// The committed world rect.
        rect: Rect,
    },
    /// Commit manual edge waypoints after a waypoint drag.
    SetEdgeWaypoints {
        /// The relationship whose waypoints changed.
        relationship: RelationshipId,
        /// The committed manual waypoints in world space.
        waypoints: Vec<Point>,
    },
    /// Delete the current selection.
    DeleteSelection {
        /// Selected entities.
        entities: Vec<EntityId>,
        /// Selected relationships.
        relationships: Vec<RelationshipId>,
    },
    /// Replace the note and area selection (in pick order).
    SelectAnnotations {
        /// Notes to select.
        notes: Vec<NoteId>,
        /// Areas to select.
        areas: Vec<AreaId>,
    },
    /// Commit a note move drag: final world rect of the note.
    MoveNote {
        /// The moved note.
        id: NoteId,
        /// The committed world rect.
        rect: Rect,
    },
    /// Commit an atomic area group move: the dragged area's final world rect,
    /// every unlocked member entity's final world position (including members
    /// of nested child areas), and every nested descendant area's final world
    /// rect.
    MoveArea {
        /// The dragged root area.
        id: AreaId,
        /// The committed world rect of `id`.
        rect: Rect,
        /// Final world positions of moved member entities, in entity ID order.
        moved_entities: Vec<(EntityId, Point)>,
        /// Final world rects of moved nested descendant areas (excludes `id`),
        /// in area ID order.
        moved_areas: Vec<(AreaId, Rect)>,
    },
    /// Delete selected notes and/or areas.
    DeleteAnnotations {
        /// Selected notes to remove.
        notes: Vec<NoteId>,
        /// Selected areas to remove.
        areas: Vec<AreaId>,
    },
}

/// What a hit test found: the diagram object, identified.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum HitOwner {
    /// An area fill (largest card-class region; picked only when nothing
    /// finer covers the point).
    Area(AreaId),
    /// An entity card body.
    Entity(EntityId),
    /// A note box.
    Note(NoteId),
    /// A column port (top priority).
    Port(EntityId, ColumnId),
    /// A collapsed card's side anchor port.
    CardPort(EntityId, Side),
    /// An edge segment region.
    Relationship(RelationshipId),
    /// An interactive selection handle (resize grip or edge waypoint).
    Handle(HandleId),
}

impl HitOwner {
    /// The region role this owner indexes as (drives hit priority).
    pub fn region_kind(self) -> RegionKind {
        match self {
            HitOwner::Port(..) | HitOwner::CardPort(..) | HitOwner::Handle(_) => RegionKind::Port,
            HitOwner::Entity(_) | HitOwner::Note(_) | HitOwner::Area(_) => RegionKind::Card,
            HitOwner::Relationship(_) => RegionKind::EdgeSegment,
        }
    }
}

/// Minimum note dimensions during a resize drag, logical px.
const MIN_NOTE_SIZE: (f64, f64) = (48.0, 32.0);
/// Minimum area dimensions during a resize drag, logical px.
const MIN_AREA_SIZE: (f64, f64) = (64.0, 48.0);

/// The canvas interaction controller. See the [crate docs](crate) for the
/// data flow.
pub struct SceneController {
    /// Geometry caches (spatial index, route cache); shared with
    /// [`crate::build_scene`].
    pub cache: SceneCache,
    /// The viewport camera (local view state; the host mirrors it into
    /// `PersonalView`).
    pub camera: Camera,
    /// Viewport size in logical pixels; set by the host on resize.
    pub viewport: Size,
    /// The active drag.
    pub drag: DragState,
    /// The owner under the pointer, if any.
    pub hover: Option<HitOwner>,
    /// Mirrored selection (kept in sync with `CanvasAction::Select`s the host
    /// applies, so group drags move the whole selection).
    pub selection: Vec<EntityId>,
    /// Mirrored relationship selection.
    pub selected_relationships: Vec<RelationshipId>,
    /// Mirrored note selection.
    pub selected_notes: Vec<NoteId>,
    /// Mirrored area selection.
    pub selected_areas: Vec<AreaId>,
    /// Live move previews in world space, per dragged entity.
    pub drag_positions: BTreeMap<EntityId, Point>,
    /// Live move/resize previews in world space, per dragged note.
    pub drag_note_rects: BTreeMap<NoteId, Rect>,
    /// Live move/resize previews in world space, per dragged area.
    pub drag_area_rects: BTreeMap<AreaId, Rect>,
    /// In-flight geometry previews beyond entity moves (resizes, waypoints).
    pub preview: DragPreview,
    /// Snapping options applied during move drags.
    pub snap: SnapOptions,
    /// Active snapping guides for the current drag frame.
    pub snap_guides: Vec<SnapGuide>,
    /// Active selection handles (resize grips, edge waypoints) indexed for
    /// hit testing and passed to [`crate::scene::SceneOptions::handles`].
    pub handles: Vec<HandleId>,
    /// Scene-side visibility and lock options passed to [`SceneCache::sync_scene`].
    pub visibility: VisibilityOptions,
    /// In-flight connection: source port and the current world point.
    pub connect: Option<(PortAnchor, Point)>,
    /// The marquee rect while a rubber band is active.
    pub marquee: Option<Rect>,
    /// Pre-sorted stationary snap lines for the active move drag (O(M log N)).
    snap_cache: Option<SnapIndex>,
}

impl SceneController {
    /// A controller with the default camera and empty caches.
    pub fn new() -> Self {
        SceneController {
            cache: SceneCache::new(),
            camera: Camera::default(),
            viewport: Size::ZERO,
            drag: DragState::None,
            hover: None,
            selection: Vec::new(),
            selected_relationships: Vec::new(),
            selected_notes: Vec::new(),
            selected_areas: Vec::new(),
            drag_positions: BTreeMap::new(),
            drag_note_rects: BTreeMap::new(),
            drag_area_rects: BTreeMap::new(),
            preview: DragPreview::default(),
            snap: SnapOptions::default(),
            snap_guides: Vec::new(),
            handles: Vec::new(),
            visibility: VisibilityOptions::default(),
            connect: None,
            marquee: None,
            snap_cache: None,
        }
    }

    /// Rebuilds the geometry caches when the document or the drag previews
    /// changed. Call once per frame before hit testing or building the scene.
    pub fn sync(&mut self, diagram: &sqlly_diagram_model::Diagram, filters: &ViewFilters) {
        if self.preview.positions != self.drag_positions {
            self.preview.positions.clone_from(&self.drag_positions);
        }
        if self.preview.notes != self.drag_note_rects {
            self.preview.notes.clone_from(&self.drag_note_rects);
        }
        if self.preview.areas != self.drag_area_rects {
            self.preview.areas.clone_from(&self.drag_area_rects);
        }
        self.cache
            .sync_scene(diagram, filters, &self.visibility, &self.preview);
        self.refresh_handles();
    }

    /// Recomputes interactive selection handles from the current selection and
    /// installs them in the spatial index.
    pub fn refresh_handles(&mut self) {
        if self.selection.is_empty()
            && self.selected_notes.is_empty()
            && self.selected_areas.is_empty()
            && self.selected_relationships.is_empty()
        {
            if !self.handles.is_empty() {
                self.handles.clear();
                self.cache.set_handles(&self.handles);
            }
            return;
        }
        let mut next = Vec::new();
        if self.selection.len() == 1
            && self.selected_notes.is_empty()
            && self.selected_areas.is_empty()
        {
            let entity = self.selection[0];
            if !self.is_entity_locked(entity) {
                for handle in ResizeHandle::ALL {
                    next.push(HandleId::Resize {
                        target: ResizeTarget::Entity(entity),
                        handle,
                    });
                }
            }
        } else if self.selected_notes.len() == 1
            && self.selection.is_empty()
            && self.selected_areas.is_empty()
        {
            let note = self.selected_notes[0];
            for handle in ResizeHandle::ALL {
                next.push(HandleId::Resize {
                    target: ResizeTarget::Note(note),
                    handle,
                });
            }
        } else if self.selected_areas.len() == 1
            && self.selection.is_empty()
            && self.selected_notes.is_empty()
        {
            let area = self.selected_areas[0];
            for handle in ResizeHandle::ALL {
                next.push(HandleId::Resize {
                    target: ResizeTarget::Area(area),
                    handle,
                });
            }
        }
        if self.selected_relationships.len() == 1
            && self.selection.is_empty()
            && self.selected_notes.is_empty()
            && self.selected_areas.is_empty()
        {
            let relationship = self.selected_relationships[0];
            let waypoint_count = self.cache.effective_waypoints(relationship).len();
            for index in 0..waypoint_count {
                next.push(HandleId::Waypoint {
                    relationship,
                    index,
                });
            }
            if let Some(route) = self.cache.route(relationship) {
                for segment in 0..route.len().saturating_sub(1) {
                    next.push(HandleId::WaypointInsert {
                        relationship,
                        segment,
                    });
                }
            }
        }
        self.handles = next;
        self.cache.set_handles(&self.handles);
    }

    /// Replaces the mirrored entity and relationship selection (the host calls
    /// this after applying selection state from any source — actions, panels,
    /// keyboard).
    pub fn set_selection(&mut self, entities: Vec<EntityId>, relationships: Vec<RelationshipId>) {
        self.selection = entities;
        self.selected_relationships = relationships;
        self.refresh_handles();
    }

    /// The currently selected notes.
    pub fn selected_notes(&self) -> &[NoteId] {
        &self.selected_notes
    }

    /// The currently selected areas.
    pub fn selected_areas(&self) -> &[AreaId] {
        &self.selected_areas
    }

    /// Replaces the mirrored note selection and refreshes handles.
    pub fn set_selected_notes(&mut self, notes: Vec<NoteId>) {
        self.selected_notes = notes;
        self.refresh_handles();
    }

    /// Replaces the mirrored area selection and refreshes handles.
    pub fn set_selected_areas(&mut self, areas: Vec<AreaId>) {
        self.selected_areas = areas;
        self.refresh_handles();
    }

    /// Replaces the entire selection across entities, relationships, notes and
    /// areas, and refreshes handles.
    pub fn set_full_selection(
        &mut self,
        entities: Vec<EntityId>,
        relationships: Vec<RelationshipId>,
        notes: Vec<NoteId>,
        areas: Vec<AreaId>,
    ) {
        self.selection = entities;
        self.selected_relationships = relationships;
        self.selected_notes = notes;
        self.selected_areas = areas;
        self.refresh_handles();
    }

    /// Clears every selection list (entities, relationships, notes and areas)
    /// and refreshes handles.
    pub fn clear_selection(&mut self) {
        self.selection.clear();
        self.selected_relationships.clear();
        self.selected_notes.clear();
        self.selected_areas.clear();
        self.refresh_handles();
    }

    /// True when at least one entity, relationship, note or area is selected.
    pub fn has_selection(&self) -> bool {
        !self.selection.is_empty()
            || !self.selected_relationships.is_empty()
            || !self.selected_notes.is_empty()
            || !self.selected_areas.is_empty()
    }

    /// Builds the delete actions for the current selection across entities,
    /// relationships, notes and areas. Returns an empty vec when nothing is
    /// selected.
    pub fn delete_selection(&self) -> Vec<CanvasAction> {
        let mut actions = Vec::new();
        if !self.selection.is_empty() || !self.selected_relationships.is_empty() {
            actions.push(CanvasAction::DeleteSelection {
                entities: self.selection.clone(),
                relationships: self.selected_relationships.clone(),
            });
        }
        if !self.selected_notes.is_empty() || !self.selected_areas.is_empty() {
            actions.push(CanvasAction::DeleteAnnotations {
                notes: self.selected_notes.clone(),
                areas: self.selected_areas.clone(),
            });
        }
        actions
    }

    /// Builds [`SceneOptions`] borrowing this controller's visibility, note
    /// and area selections, drag previews, handles and snap guides.
    pub fn scene_options(&self) -> SceneOptions<'_> {
        SceneOptions {
            visibility: &self.visibility,
            selected_areas: &self.selected_areas,
            selected_notes: &self.selected_notes,
            preview: &self.preview,
            handles: &self.handles,
            snap_guides: &self.snap_guides,
            ..SceneOptions::default()
        }
    }

    /// Selects every visible entity, relationship, note and area according to
    /// `filters` and `self.visibility`, and returns the resulting
    /// [`CanvasAction::Select`]. Returns `None` when nothing is visible and
    /// the selection was already empty.
    pub fn select_all_visible(
        &mut self,
        diagram: &sqlly_diagram_model::Diagram,
        filters: &ViewFilters,
    ) -> Option<CanvasAction> {
        let vis = effective_visibility(diagram, filters, &self.visibility);
        let entities: Vec<EntityId> = diagram
            .entities
            .keys()
            .copied()
            .filter(|id| vis.entity_visible(*id))
            .collect();
        let relationships: Vec<RelationshipId> = diagram
            .relationships
            .keys()
            .copied()
            .filter(|id| vis.relationship_visible(*id))
            .collect();
        let notes: Vec<NoteId> = diagram.notes.keys().copied().collect();
        let areas: Vec<AreaId> = diagram
            .areas
            .keys()
            .copied()
            .filter(|id| vis.area_visible(*id))
            .collect();
        let had_any = self.has_selection();
        let has_any = !entities.is_empty()
            || !relationships.is_empty()
            || !notes.is_empty()
            || !areas.is_empty();
        if !had_any && !has_any {
            return None;
        }
        self.selection = entities.clone();
        self.selected_relationships = relationships.clone();
        self.selected_notes = notes;
        self.selected_areas = areas;
        self.refresh_handles();
        Some(CanvasAction::Select {
            entities,
            relationships,
        })
    }

    /// Nudges the current selection by `(dx, dy)` in world units.
    ///
    /// - When entities are selected, moves every unlocked selected entity via
    ///   [`CanvasAction::MoveEntities`].
    /// - Otherwise when a single note is selected, moves it via
    ///   [`CanvasAction::MoveNote`].
    /// - Otherwise when a single area is selected, moves it together with its
    ///   nested descendant areas and unlocked member entities atomically via
    ///   [`CanvasAction::MoveArea`].
    ///
    /// Returns `None` when `(dx, dy)` is zero or nothing movable is selected.
    pub fn nudge_selection(
        &self,
        diagram: &sqlly_diagram_model::Diagram,
        dx: Fixed,
        dy: Fixed,
    ) -> Option<CanvasAction> {
        if dx == Fixed::ZERO && dy == Fixed::ZERO {
            return None;
        }
        if !self.selection.is_empty() {
            let mut seen = BTreeSet::new();
            let mut moves = Vec::new();
            for &entity in &self.selection {
                if !seen.insert(entity)
                    || self.is_entity_locked(entity)
                    || !diagram.entities.contains_key(&entity)
                {
                    continue;
                }
                let pos = self
                    .cache
                    .card_position(diagram, entity)
                    .unwrap_or_default();
                moves.push((entity, pos.translate(dx, dy)));
            }
            return (!moves.is_empty()).then_some(CanvasAction::MoveEntities { moves });
        }
        if self.selected_notes.len() == 1 {
            let id = self.selected_notes[0];
            let original = self
                .cache
                .note_rect(id)
                .or_else(|| diagram.notes.get(&id).map(|note| geom_rect(note.rect)))?;
            return Some(CanvasAction::MoveNote {
                id,
                rect: original.translate(dx, dy),
            });
        }
        if self.selected_areas.len() == 1 {
            let id = self.selected_areas[0];
            let original = self
                .cache
                .area_rect(id)
                .or_else(|| diagram.areas.get(&id).map(|area| geom_rect(area.rect)))?;
            let (descendants, members) = collect_area_group(diagram, id);
            let moved_areas: Vec<(AreaId, Rect)> = descendants
                .into_iter()
                .filter_map(|child| {
                    let rect = self
                        .cache
                        .area_rect(child)
                        .or_else(|| diagram.areas.get(&child).map(|a| geom_rect(a.rect)))?;
                    Some((child, rect.translate(dx, dy)))
                })
                .collect();
            let moved_entities: Vec<(EntityId, Point)> = members
                .into_iter()
                .filter(|ent| diagram.entities.contains_key(ent) && !self.is_entity_locked(*ent))
                .map(|ent| {
                    let pos = self.cache.card_position(diagram, ent).unwrap_or_default();
                    (ent, pos.translate(dx, dy))
                })
                .collect();
            return Some(CanvasAction::MoveArea {
                id,
                rect: original.translate(dx, dy),
                moved_entities,
                moved_areas,
            });
        }
        None
    }

    /// Aligns the unlocked selected entities along `align` using
    /// [`crate::arrange::align_moves`]. Returns `None` when fewer than two
    /// movable entities are selected or every entity already sits on the line.
    pub fn align_selection(
        &self,
        diagram: &sqlly_diagram_model::Diagram,
        align: Align,
    ) -> Option<CanvasAction> {
        let rects = self.movable_selected_entity_rects(diagram);
        if rects.len() < 2 {
            return None;
        }
        let moves = align_moves(&rects, align);
        (!moves.is_empty()).then_some(CanvasAction::MoveEntities { moves })
    }

    /// Distributes the unlocked selected entities evenly along `axis` using
    /// [`crate::arrange::distribute_moves`]. Returns `None` when fewer than
    /// three movable entities are selected or positions are already even.
    pub fn distribute_selection(
        &self,
        diagram: &sqlly_diagram_model::Diagram,
        axis: DistributeAxis,
    ) -> Option<CanvasAction> {
        let rects = self.movable_selected_entity_rects(diagram);
        let moves = distribute_moves(&rects, axis);
        (!moves.is_empty()).then_some(CanvasAction::MoveEntities { moves })
    }

    fn is_entity_locked(&self, entity: EntityId) -> bool {
        self.visibility.locked.contains(&entity) || self.cache.visibility().is_locked(entity)
    }

    fn movable_selected_entity_rects(
        &self,
        diagram: &sqlly_diagram_model::Diagram,
    ) -> BTreeMap<EntityId, Rect> {
        let empty = BTreeMap::new();
        self.selection
            .iter()
            .copied()
            .filter(|id| !self.is_entity_locked(*id))
            .filter_map(|id| {
                let rect = self
                    .cache
                    .card_rect(id)
                    .or_else(|| card_rect(diagram, id, &empty))?;
                Some((id, rect))
            })
            .collect()
    }

    /// The world point under a viewport position.
    pub fn world_at(&self, screen: ScreenPos) -> Point {
        self.camera.screen_to_world(screen)
    }

    /// Pointer-centric zoom by `factor` (clamped by the geometry camera).
    pub fn zoom_at(&mut self, screen: ScreenPos, factor: f64) {
        self.camera = self.camera.zoom_at(screen, factor);
    }

    /// Absolute zoom keeping `screen` fixed (zoom indicator scrubbing).
    pub fn zoom_to(&mut self, screen: ScreenPos, zoom: f64) {
        self.camera = self.camera.zoom_to(screen, zoom);
    }

    /// Fits the given world content rect into the viewport with a one-pixel
    /// gutter.
    pub fn fit_content(&mut self, content: Rect) {
        let pad =
            sqlly_diagram_geometry::Fixed::from_raw(16 * sqlly_diagram_geometry::UNITS_PER_PIXEL);
        self.camera = self.camera.fit(content, self.viewport, pad);
    }

    /// Handles a pointer press. Returns the action to stage immediately
    /// (selection changes), if any.
    pub fn press(
        &mut self,
        screen: ScreenPos,
        button: PointerButton,
        mods: CanvasModifiers,
        diagram: &sqlly_diagram_model::Diagram,
    ) -> Option<CanvasAction> {
        let world = self.world_at(screen);
        self.snap_cache = None;
        match button {
            PointerButton::Middle => {
                self.drag = DragState::Pan {
                    last_screen: screen,
                };
                None
            }
            PointerButton::Secondary => None, // context menus are host-owned
            PointerButton::Primary => match self.cache.hit_detailed(world) {
                Some(hit) => match hit.owner {
                    HitOwner::Handle(handle) => {
                        self.begin_handle_drag(handle, world);
                        None
                    }
                    HitOwner::Port(entity, column) => {
                        let side = hit.side.unwrap_or(Side::Right);
                        let anchor = self
                            .cache
                            .port_anchor_on_side(diagram, entity, column, side)?;
                        self.drag = DragState::Connect { from: anchor };
                        self.connect = Some((anchor, world));
                        None
                    }
                    HitOwner::CardPort(entity, side) => {
                        let anchor = self.cache.card_anchor(entity, side)?;
                        self.drag = DragState::Connect { from: anchor };
                        self.connect = Some((anchor, world));
                        None
                    }
                    HitOwner::Entity(entity) => {
                        let already = self.selection.contains(&entity);
                        let mut next = self.selection.clone();
                        if mods.shift {
                            if already {
                                next.retain(|e| *e != entity);
                            } else {
                                next.push(entity);
                            }
                            self.selection = next.clone();
                            self.drag = DragState::None;
                            self.snap_cache = None;
                            self.refresh_handles();
                            return Some(CanvasAction::Select {
                                entities: next,
                                relationships: self.selected_relationships.clone(),
                            });
                        }
                        let cleared_annotations =
                            !self.selected_notes.is_empty() || !self.selected_areas.is_empty();
                        if !already || cleared_annotations {
                            if !already {
                                next = vec![entity];
                                self.selection = next.clone();
                            }
                            self.selected_notes.clear();
                            self.selected_areas.clear();
                            self.refresh_handles();
                        }
                        let originals: BTreeMap<EntityId, Point> = self
                            .selection
                            .iter()
                            .filter(|id| !self.is_entity_locked(**id))
                            .filter_map(|id| {
                                self.cache.card_position(diagram, *id).map(|p| (*id, p))
                            })
                            .collect();
                        self.snap_cache = if !originals.is_empty() && self.snap.enabled {
                            Some(build_move_snap_index(&self.cache, &originals))
                        } else {
                            None
                        };
                        self.drag = if originals.is_empty() {
                            DragState::None
                        } else {
                            DragState::Move {
                                origin: world,
                                originals,
                            }
                        };
                        (!already || cleared_annotations).then(|| CanvasAction::Select {
                            entities: next,
                            relationships: self.selected_relationships.clone(),
                        })
                    }
                    HitOwner::Relationship(relationship) => {
                        let already = self.selected_relationships.contains(&relationship);
                        let mut next = self.selected_relationships.clone();
                        if mods.shift {
                            if already {
                                next.retain(|r| *r != relationship);
                            } else {
                                next.push(relationship);
                            }
                        } else {
                            if !already {
                                next = vec![relationship];
                            }
                            self.selected_notes.clear();
                            self.selected_areas.clear();
                        }
                        self.selection.clear();
                        self.selected_relationships = next.clone();
                        self.drag = DragState::None;
                        self.refresh_handles();
                        Some(CanvasAction::Select {
                            entities: Vec::new(),
                            relationships: next,
                        })
                    }
                    HitOwner::Note(note) => {
                        let already = self.selected_notes.contains(&note);
                        if mods.shift {
                            if already {
                                self.selected_notes.retain(|n| *n != note);
                            } else {
                                self.selected_notes.push(note);
                            }
                            self.drag = DragState::None;
                            self.refresh_handles();
                            return Some(CanvasAction::SelectAnnotations {
                                notes: self.selected_notes.clone(),
                                areas: self.selected_areas.clone(),
                            });
                        }
                        let selection_changed = self.selected_notes != [note]
                            || !self.selection.is_empty()
                            || !self.selected_relationships.is_empty()
                            || !self.selected_areas.is_empty();
                        if selection_changed {
                            self.selection.clear();
                            self.selected_relationships.clear();
                            self.selected_areas.clear();
                            self.selected_notes = vec![note];
                            self.refresh_handles();
                        }
                        let original = self
                            .cache
                            .note_rect(note)
                            .or_else(|| diagram.notes.get(&note).map(|n| geom_rect(n.rect)));
                        self.snap_cache = match original {
                            Some(original) if self.snap.enabled => {
                                Some(build_note_snap_index(&self.cache, note, original))
                            }
                            _ => None,
                        };
                        self.drag = match original {
                            Some(original) => DragState::MoveNote {
                                id: note,
                                origin: world,
                                original,
                            },
                            None => DragState::None,
                        };
                        selection_changed.then(|| CanvasAction::SelectAnnotations {
                            notes: vec![note],
                            areas: Vec::new(),
                        })
                    }
                    HitOwner::Area(area) => {
                        let already = self.selected_areas.contains(&area);
                        if mods.shift {
                            if already {
                                self.selected_areas.retain(|a| *a != area);
                            } else {
                                self.selected_areas.push(area);
                            }
                            self.drag = DragState::None;
                            self.refresh_handles();
                            return Some(CanvasAction::SelectAnnotations {
                                notes: self.selected_notes.clone(),
                                areas: self.selected_areas.clone(),
                            });
                        }
                        let selection_changed = self.selected_areas != [area]
                            || !self.selection.is_empty()
                            || !self.selected_relationships.is_empty()
                            || !self.selected_notes.is_empty();
                        if selection_changed {
                            self.selection.clear();
                            self.selected_relationships.clear();
                            self.selected_notes.clear();
                            self.selected_areas = vec![area];
                            self.refresh_handles();
                        }
                        let original = self
                            .cache
                            .area_rect(area)
                            .or_else(|| diagram.areas.get(&area).map(|a| geom_rect(a.rect)));
                        self.drag = match original {
                            Some(original) => {
                                let (descendants, members) = collect_area_group(diagram, area);
                                let original_areas: BTreeMap<AreaId, Rect> = descendants
                                    .into_iter()
                                    .filter_map(|child| {
                                        let rect = self.cache.area_rect(child).or_else(|| {
                                            diagram.areas.get(&child).map(|a| geom_rect(a.rect))
                                        })?;
                                        Some((child, rect))
                                    })
                                    .collect();
                                let original_entities: BTreeMap<EntityId, Point> = members
                                    .into_iter()
                                    .filter(|ent| {
                                        diagram.entities.contains_key(ent)
                                            && !self.is_entity_locked(*ent)
                                    })
                                    .map(|ent| {
                                        let pos = self
                                            .cache
                                            .card_position(diagram, ent)
                                            .unwrap_or_default();
                                        (ent, pos)
                                    })
                                    .collect();
                                self.snap_cache = if self.snap.enabled {
                                    Some(build_area_snap_index(
                                        &self.cache,
                                        area,
                                        original,
                                        &original_areas,
                                        &original_entities,
                                    ))
                                } else {
                                    None
                                };
                                DragState::MoveArea {
                                    id: area,
                                    origin: world,
                                    original,
                                    original_areas,
                                    original_entities,
                                }
                            }
                            None => {
                                self.snap_cache = None;
                                DragState::None
                            }
                        };
                        selection_changed.then(|| CanvasAction::SelectAnnotations {
                            notes: Vec::new(),
                            areas: vec![area],
                        })
                    }
                },
                None => self.begin_marquee(world),
            },
        }
    }

    fn begin_marquee(&mut self, world: Point) -> Option<CanvasAction> {
        self.drag = DragState::Marquee { origin: world };
        self.marquee = None;
        let had_primary = !self.selection.is_empty() || !self.selected_relationships.is_empty();
        let had_annotations = !self.selected_notes.is_empty() || !self.selected_areas.is_empty();
        if !had_primary && !had_annotations {
            None
        } else {
            self.selection.clear();
            self.selected_relationships.clear();
            self.selected_notes.clear();
            self.selected_areas.clear();
            self.refresh_handles();
            if had_primary {
                Some(CanvasAction::Select {
                    entities: Vec::new(),
                    relationships: Vec::new(),
                })
            } else {
                Some(CanvasAction::SelectAnnotations {
                    notes: Vec::new(),
                    areas: Vec::new(),
                })
            }
        }
    }

    fn begin_handle_drag(&mut self, handle: HandleId, world: Point) {
        match handle {
            HandleId::Resize { target, handle } => {
                let original = match target {
                    ResizeTarget::Entity(entity) => {
                        if self.cache.visibility().is_locked(entity) {
                            return;
                        }
                        self.cache.card_rect(entity)
                    }
                    ResizeTarget::Note(note) => self.cache.note_rect(note),
                    ResizeTarget::Area(area) => self.cache.area_rect(area),
                };
                if let Some(original) = original {
                    self.drag = DragState::Resize {
                        target,
                        handle,
                        original,
                    };
                }
            }
            HandleId::Waypoint {
                relationship,
                index,
            } => {
                let original = self.cache.effective_waypoints(relationship).to_vec();
                if index < original.len() {
                    self.preview
                        .waypoints
                        .insert(relationship, original.clone());
                    self.drag = DragState::Waypoint {
                        relationship,
                        index,
                        original,
                    };
                }
            }
            HandleId::WaypointInsert {
                relationship,
                segment,
            } => {
                let original = self.cache.effective_waypoints(relationship).to_vec();
                let index = segment.min(original.len());
                let mut working = original.clone();
                working.insert(index, world);
                self.preview.waypoints.insert(relationship, working);
                self.drag = DragState::Waypoint {
                    relationship,
                    index,
                    original,
                };
            }
        }
    }

    /// Handles a pointer move: updates hover, applies pan, advances the drag
    /// previews. Actions are returned on press/release; moves only update
    /// preview state.
    pub fn move_pointer(
        &mut self,
        screen: ScreenPos,
        diagram: &sqlly_diagram_model::Diagram,
        filters: &ViewFilters,
    ) -> Option<CanvasAction> {
        let world = self.world_at(screen);
        match &mut self.drag {
            DragState::None => {
                self.hover = self.cache.hit(world).map(|(owner, _)| owner);
                None
            }
            DragState::Pan { last_screen } => {
                let dx = screen.x - last_screen.x;
                let dy = screen.y - last_screen.y;
                *last_screen = screen;
                self.pan_by_screen(dx, dy);
                None
            }
            DragState::Marquee { origin } => {
                self.marquee = Some(Rect::from_corners(*origin, world));
                None
            }
            DragState::Move { origin, originals } => {
                let raw_dx = world.x - origin.x;
                let raw_dy = world.y - origin.y;
                let (dx, dy) = if self.snap.enabled {
                    let index = self
                        .snap_cache
                        .get_or_insert_with(|| build_move_snap_index(&self.cache, originals));
                    let snapped = index.snap((raw_dx, raw_dy), &self.snap);
                    self.snap_guides = snapped.guides;
                    (snapped.dx, snapped.dy)
                } else {
                    self.snap_guides.clear();
                    (raw_dx, raw_dy)
                };
                if self.drag_positions.len() == originals.len()
                    && self.preview.positions.len() == originals.len()
                {
                    for (id, p) in originals.iter() {
                        let next = p.translate(dx, dy);
                        if let Some(slot) = self.drag_positions.get_mut(id) {
                            *slot = next;
                        } else {
                            self.drag_positions.insert(*id, next);
                        }
                        if let Some(slot) = self.preview.positions.get_mut(id) {
                            *slot = next;
                        } else {
                            self.preview.positions.insert(*id, next);
                        }
                    }
                } else {
                    self.drag_positions.clear();
                    self.preview.positions.clear();
                    for (id, p) in originals.iter() {
                        let next = p.translate(dx, dy);
                        self.drag_positions.insert(*id, next);
                        self.preview.positions.insert(*id, next);
                    }
                }
                // Drag previews move card geometry: resync so hit regions and
                // the cheap drag routes follow the pointer.
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                None
            }
            DragState::MoveNote {
                id,
                origin,
                original,
            } => {
                let raw_dx = world.x - origin.x;
                let raw_dy = world.y - origin.y;
                let (dx, dy) = if self.snap.enabled {
                    let index = self
                        .snap_cache
                        .get_or_insert_with(|| build_note_snap_index(&self.cache, *id, *original));
                    let snapped = index.snap((raw_dx, raw_dy), &self.snap);
                    self.snap_guides = snapped.guides;
                    (snapped.dx, snapped.dy)
                } else {
                    self.snap_guides.clear();
                    (raw_dx, raw_dy)
                };
                let next = original.translate(dx, dy);
                self.drag_note_rects.insert(*id, next);
                self.preview.notes.insert(*id, next);
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                None
            }
            DragState::MoveArea {
                id,
                origin,
                original,
                original_areas,
                original_entities,
            } => {
                let raw_dx = world.x - origin.x;
                let raw_dy = world.y - origin.y;
                let (dx, dy) = if self.snap.enabled {
                    let index = self.snap_cache.get_or_insert_with(|| {
                        build_area_snap_index(
                            &self.cache,
                            *id,
                            *original,
                            original_areas,
                            original_entities,
                        )
                    });
                    let snapped = index.snap((raw_dx, raw_dy), &self.snap);
                    self.snap_guides = snapped.guides;
                    (snapped.dx, snapped.dy)
                } else {
                    self.snap_guides.clear();
                    (raw_dx, raw_dy)
                };
                let expected_areas = 1 + original_areas.len();
                if self.drag_area_rects.len() == expected_areas
                    && self.preview.areas.len() == expected_areas
                {
                    let root_next = original.translate(dx, dy);
                    self.drag_area_rects.insert(*id, root_next);
                    self.preview.areas.insert(*id, root_next);
                    for (child_id, child_rect) in original_areas.iter() {
                        let next = child_rect.translate(dx, dy);
                        self.drag_area_rects.insert(*child_id, next);
                        self.preview.areas.insert(*child_id, next);
                    }
                } else {
                    self.drag_area_rects.clear();
                    self.preview.areas.clear();
                    let root_next = original.translate(dx, dy);
                    self.drag_area_rects.insert(*id, root_next);
                    self.preview.areas.insert(*id, root_next);
                    for (child_id, child_rect) in original_areas.iter() {
                        let next = child_rect.translate(dx, dy);
                        self.drag_area_rects.insert(*child_id, next);
                        self.preview.areas.insert(*child_id, next);
                    }
                }
                if self.drag_positions.len() == original_entities.len()
                    && self.preview.positions.len() == original_entities.len()
                {
                    for (ent_id, pos) in original_entities.iter() {
                        let next = pos.translate(dx, dy);
                        if let Some(slot) = self.drag_positions.get_mut(ent_id) {
                            *slot = next;
                        } else {
                            self.drag_positions.insert(*ent_id, next);
                        }
                        if let Some(slot) = self.preview.positions.get_mut(ent_id) {
                            *slot = next;
                        } else {
                            self.preview.positions.insert(*ent_id, next);
                        }
                    }
                } else {
                    self.drag_positions.clear();
                    self.preview.positions.clear();
                    for (ent_id, pos) in original_entities.iter() {
                        let next = pos.translate(dx, dy);
                        self.drag_positions.insert(*ent_id, next);
                        self.preview.positions.insert(*ent_id, next);
                    }
                }
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                None
            }
            DragState::Connect { .. } => {
                self.hover = self.cache.hit(world).map(|(owner, _)| owner);
                if let Some((_, current)) = &mut self.connect {
                    *current = world;
                }
                None
            }
            DragState::Resize {
                target,
                handle,
                original,
            } => {
                let (min_w, min_h) = match *target {
                    ResizeTarget::Entity(_) => (MIN_CARD_WIDTH, HEADER_HEIGHT),
                    ResizeTarget::Note(_) => MIN_NOTE_SIZE,
                    ResizeTarget::Area(_) => MIN_AREA_SIZE,
                };
                let min = Size::new(
                    Fixed::from_f64(min_w).unwrap_or(Fixed::ZERO),
                    Fixed::from_f64(min_h).unwrap_or(Fixed::ZERO),
                );
                let next = resize_rect(*original, *handle, world, min);
                match *target {
                    ResizeTarget::Entity(entity) => {
                        self.drag_positions.insert(entity, next.origin);
                        self.preview.positions.insert(entity, next.origin);
                        self.preview.sizes.insert(entity, next.size);
                    }
                    ResizeTarget::Note(note) => {
                        self.drag_note_rects.insert(note, next);
                        self.preview.notes.insert(note, next);
                    }
                    ResizeTarget::Area(area) => {
                        self.drag_area_rects.insert(area, next);
                        self.preview.areas.insert(area, next);
                    }
                }
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                None
            }
            DragState::Waypoint {
                relationship,
                index,
                ..
            } => {
                if let Some(points) = self.preview.waypoints.get_mut(relationship)
                    && let Some(slot) = points.get_mut(*index)
                {
                    *slot = world;
                }
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                None
            }
        }
    }

    /// Handles a pointer release, finishing the active drag. Returns the
    /// staged action, if any.
    pub fn release(
        &mut self,
        _screen: ScreenPos,
        diagram: &sqlly_diagram_model::Diagram,
        filters: &ViewFilters,
    ) -> Option<CanvasAction> {
        self.snap_cache = None;
        match std::mem::replace(&mut self.drag, DragState::None) {
            DragState::None => None,
            DragState::Pan { .. } => None,
            DragState::Marquee { origin } => {
                let rect = self
                    .marquee
                    .take()
                    .unwrap_or_else(|| Rect::from_corners(origin, origin));
                let picked = self.entities_in_rect(rect);
                let relationships = std::mem::take(&mut self.selected_relationships);
                self.selected_notes.clear();
                self.selected_areas.clear();
                self.selection = picked.clone();
                self.refresh_handles();
                if picked.is_empty() && relationships.is_empty() {
                    None
                } else {
                    Some(CanvasAction::Select {
                        entities: picked,
                        relationships,
                    })
                }
            }
            DragState::Move { originals, .. } => {
                let previews = std::mem::take(&mut self.drag_positions);
                self.preview.positions.clear();
                self.snap_guides.clear();
                let moved = previews
                    .iter()
                    .any(|(id, p)| originals.get(id).is_some_and(|o| o != p));
                // Drop the cheap drag-frame routes so the committed frame
                // reroutes affected edges with the full search budget while
                // retaining full-quality routes for unaffected edges.
                self.cache.evict_cheap_routes();
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                if moved {
                    Some(CanvasAction::MoveEntities {
                        moves: previews.into_iter().collect(),
                    })
                } else {
                    None
                }
            }
            DragState::MoveNote { id, original, .. } => {
                let final_rect = self
                    .drag_note_rects
                    .remove(&id)
                    .or_else(|| self.preview.notes.remove(&id))
                    .unwrap_or(original);
                self.preview.notes.remove(&id);
                self.snap_guides.clear();
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                self.refresh_handles();
                (final_rect != original).then_some(CanvasAction::MoveNote {
                    id,
                    rect: final_rect,
                })
            }
            DragState::MoveArea {
                id,
                original,
                original_areas,
                original_entities,
                ..
            } => {
                let mut area_previews = std::mem::take(&mut self.drag_area_rects);
                let entity_previews = std::mem::take(&mut self.drag_positions);
                self.preview.areas.clear();
                self.preview.positions.clear();
                self.snap_guides.clear();
                let final_rect = area_previews.remove(&id).unwrap_or(original);
                let moved = final_rect != original
                    || entity_previews
                        .iter()
                        .any(|(ent, pos)| original_entities.get(ent).is_some_and(|o| o != pos))
                    || area_previews
                        .iter()
                        .any(|(child, r)| original_areas.get(child).is_some_and(|o| o != r));
                self.cache.evict_cheap_routes();
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                self.refresh_handles();
                if moved {
                    let moved_areas: Vec<(AreaId, Rect)> = original_areas
                        .keys()
                        .filter_map(|child| area_previews.remove(child).map(|r| (*child, r)))
                        .collect();
                    let moved_entities: Vec<(EntityId, Point)> =
                        entity_previews.into_iter().collect();
                    Some(CanvasAction::MoveArea {
                        id,
                        rect: final_rect,
                        moved_entities,
                        moved_areas,
                    })
                } else {
                    None
                }
            }
            DragState::Connect { from } => {
                let (_, world) = self.connect.take()?;
                let hit = self.cache.hit_detailed(world)?;
                let target = match hit.owner {
                    HitOwner::Port(entity, column) => {
                        if entity == from.entity {
                            return None; // no self-connections from a drag
                        }
                        let side = hit.side.unwrap_or(Side::Right);
                        self.cache
                            .port_anchor_on_side(diagram, entity, column, side)?
                    }
                    HitOwner::CardPort(entity, side) => {
                        if entity == from.entity {
                            return None;
                        }
                        self.cache.card_anchor(entity, side)?
                    }
                    _ => return None,
                };
                Some(CanvasAction::ConnectPorts {
                    source: from,
                    target,
                })
            }
            DragState::Resize {
                target, original, ..
            } => {
                let final_rect = match target {
                    ResizeTarget::Entity(entity) => {
                        let origin = self
                            .drag_positions
                            .remove(&entity)
                            .or_else(|| self.preview.positions.remove(&entity))
                            .unwrap_or(original.origin);
                        self.preview.positions.remove(&entity);
                        let size = self.preview.sizes.remove(&entity).unwrap_or(original.size);
                        Rect::new(origin, size)
                    }
                    ResizeTarget::Note(note) => {
                        let rect = self
                            .drag_note_rects
                            .remove(&note)
                            .or_else(|| self.preview.notes.remove(&note))
                            .unwrap_or(original);
                        self.preview.notes.remove(&note);
                        rect
                    }
                    ResizeTarget::Area(area) => {
                        let rect = self
                            .drag_area_rects
                            .remove(&area)
                            .or_else(|| self.preview.areas.remove(&area))
                            .unwrap_or(original);
                        self.preview.areas.remove(&area);
                        rect
                    }
                };
                self.cache.evict_cheap_routes();
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                self.refresh_handles();
                (final_rect != original).then_some(CanvasAction::Resize {
                    target,
                    rect: final_rect,
                })
            }
            DragState::Waypoint {
                relationship,
                original,
                ..
            } => {
                let waypoints = self
                    .preview
                    .waypoints
                    .remove(&relationship)
                    .unwrap_or_else(|| original.clone());
                self.cache.evict_cheap_routes();
                self.cache
                    .sync_scene(diagram, filters, &self.visibility, &self.preview);
                self.refresh_handles();
                (waypoints != original).then_some(CanvasAction::SetEdgeWaypoints {
                    relationship,
                    waypoints,
                })
            }
        }
    }

    /// Cancels the active drag (Esc). True when something was cancelled.
    pub fn cancel(&mut self) -> bool {
        let had = !matches!(self.drag, DragState::None);
        self.drag = DragState::None;
        self.snap_cache = None;
        self.drag_positions.clear();
        self.drag_note_rects.clear();
        self.drag_area_rects.clear();
        self.preview = DragPreview::default();
        self.snap_guides.clear();
        self.connect = None;
        self.marquee = None;
        had
    }

    /// Entities under (or owning the ports under) a world rect, in hit
    /// priority order, deduplicated.
    pub fn entities_in_rect(&self, rect: Rect) -> Vec<EntityId> {
        type PriorityKey = (Reverse<i32>, i128, HitOwner, RegionHandle);
        #[inline]
        fn region_priority(r: &Region<HitOwner>) -> PriorityKey {
            let area =
                (r.bounds.width().raw() as i128).abs() * (r.bounds.height().raw() as i128).abs();
            (Reverse(r.z_order), area, r.owner, r.handle)
        }

        // First collect the highest-priority port hit per entity (skips sorting
        // up to 20 duplicate ports per card and skips all edge segments).
        let mut best_port: FastMap<EntityId, PriorityKey> = FastMap::default();
        for region in self
            .cache
            .index
            .query_kind_rect_iter(RegionKind::Port, rect)
        {
            let entity = match region.owner {
                HitOwner::Port(entity, _) | HitOwner::CardPort(entity, _) => entity,
                _ => continue,
            };
            let key = region_priority(region);
            best_port
                .entry(entity)
                .and_modify(|prev| {
                    if key < *prev {
                        *prev = key;
                    }
                })
                .or_insert(key);
        }

        let mut port_ordered: Vec<(PriorityKey, EntityId)> = best_port
            .iter()
            .map(|(&entity, &key)| (key, entity))
            .collect();
        port_ordered.sort_unstable_by_key(|&(key, _)| key);

        let mut seen: FastSet<EntityId> =
            FastSet::with_capacity_and_hasher(port_ordered.len(), Default::default());
        let mut picked: Vec<EntityId> = Vec::with_capacity(port_ordered.len());
        for (_, entity) in port_ordered {
            if seen.insert(entity) {
                picked.push(entity);
            }
        }

        // Then add any entity whose card body intersects `rect` without a port
        // inside `rect`, in card priority order.
        let mut card_ordered: Vec<(PriorityKey, EntityId)> = Vec::new();
        for region in self
            .cache
            .index
            .query_kind_rect_iter(RegionKind::Card, rect)
        {
            if let HitOwner::Entity(entity) = region.owner
                && !seen.contains(&entity)
            {
                card_ordered.push((region_priority(region), entity));
            }
        }
        if !card_ordered.is_empty() {
            card_ordered.sort_unstable_by_key(|&(key, _)| key);
            picked.reserve(card_ordered.len());
            for (_, entity) in card_ordered {
                if seen.insert(entity) {
                    picked.push(entity);
                }
            }
        }
        picked
    }

    /// The port anchor for an entity's column on the right side, or `None`
    /// when the entity or column is missing.
    pub fn port_anchor(
        &self,
        diagram: &sqlly_diagram_model::Diagram,
        entity: EntityId,
        column: ColumnId,
    ) -> Option<PortAnchor> {
        self.cache
            .port_anchor_on_side(diagram, entity, column, Side::Right)
    }

    /// Pans by a viewport-space delta, keeping the pan inside the coordinate
    /// bounds (non-finite deltas are ignored). Content follows the delta:
    /// the camera's pan is the world position shown at the viewport's
    /// top-left corner.
    pub fn pan_by_screen(&mut self, dx: f64, dy: f64) {
        if !dx.is_finite() || !dy.is_finite() {
            return;
        }
        let (px, py) = self.camera.pan.as_f64();
        let zoom = self.camera.zoom.max(f64::MIN_POSITIVE);
        if let (Some(x), Some(y)) = (
            sqlly_diagram_geometry::Fixed::from_f64(px - dx / zoom),
            sqlly_diagram_geometry::Fixed::from_f64(py - dy / zoom),
        ) {
            self.camera.pan = Point::new(x, y);
        }
    }
}

impl Default for SceneController {
    fn default() -> Self {
        Self::new()
    }
}

/// Convenience wrapper: the topmost owner at a world point through a shared
/// cache (the controller's press/move paths use the same function).
pub fn hit_test_owner(cache: &SceneCache, world: Point) -> Option<(HitOwner, RegionKind)> {
    hit_test(&cache.index, world).map(|hit| (hit.owner, hit.kind))
}

/// Convenience wrapper: every owner intersecting a world rect, in priority
/// order.
pub fn hits_in_rect_owners(cache: &SceneCache, rect: Rect) -> Vec<(HitOwner, RegionKind)> {
    hits_in_rect(&cache.index, rect)
        .into_iter()
        .map(|hit| (hit.owner, hit.kind))
        .collect()
}

fn build_move_snap_index(cache: &SceneCache, originals: &BTreeMap<EntityId, Point>) -> SnapIndex {
    let moving: Vec<Rect> = originals
        .iter()
        .filter_map(|(id, pos)| cache.card_size(*id).map(|size| Rect::new(*pos, size)))
        .collect();
    let others: Vec<Rect> = cache
        .visible_entities()
        .filter(|id| !originals.contains_key(id))
        .filter_map(|id| cache.card_rect(id))
        .collect();
    SnapIndex::new(moving, &others)
}

fn build_note_snap_index(cache: &SceneCache, id: NoteId, original: Rect) -> SnapIndex {
    let mut others: Vec<Rect> = cache
        .visible_entities()
        .filter_map(|ent| cache.card_rect(ent))
        .collect();
    others.extend(
        cache
            .visible_notes()
            .filter(|note| *note != id)
            .filter_map(|note| cache.note_rect(note)),
    );
    SnapIndex::new(vec![original], &others)
}

fn build_area_snap_index(
    cache: &SceneCache,
    id: AreaId,
    original: Rect,
    original_areas: &BTreeMap<AreaId, Rect>,
    original_entities: &BTreeMap<EntityId, Point>,
) -> SnapIndex {
    let mut others: Vec<Rect> = cache
        .visible_areas()
        .filter(|area| *area != id && !original_areas.contains_key(area))
        .filter_map(|area| cache.area_rect(area))
        .collect();
    others.extend(
        cache
            .visible_entities()
            .filter(|ent| !original_entities.contains_key(ent))
            .filter_map(|ent| cache.card_rect(ent)),
    );
    SnapIndex::new(vec![original], &others)
}

/// Collects every nested descendant area of `root` (excluding `root` itself)
/// and every member entity of `root` and its descendants, in deterministic ID
/// order. Guards against cyclic `parent` references with a visited set.
fn collect_area_group(
    diagram: &sqlly_diagram_model::Diagram,
    root: AreaId,
) -> (Vec<AreaId>, Vec<EntityId>) {
    let mut children: BTreeMap<AreaId, Vec<AreaId>> = BTreeMap::new();
    for (id, area) in &diagram.areas {
        if let Some(parent) = area.parent {
            children.entry(parent).or_default().push(*id);
        }
    }
    let mut visited: BTreeSet<AreaId> = BTreeSet::from([root]);
    let mut descendants: BTreeSet<AreaId> = BTreeSet::new();
    let mut members: BTreeSet<EntityId> = BTreeSet::new();
    let mut queue: VecDeque<AreaId> = VecDeque::from([root]);

    while let Some(current) = queue.pop_front() {
        if let Some(area) = diagram.areas.get(&current) {
            members.extend(area.members.iter().copied());
        }
        if let Some(kids) = children.get(&current) {
            for &child in kids {
                if visited.insert(child) {
                    descendants.insert(child);
                    queue.push_back(child);
                }
            }
        }
    }

    (
        descendants.into_iter().collect(),
        members.into_iter().collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arrange::ResizeHandle;
    use crate::testfix::{Fixture, fx};
    use sqlly_diagram_model::{DisplayMode, ViewFilters};

    fn mods() -> CanvasModifiers {
        CanvasModifiers::default()
    }

    fn to_screen(controller: &SceneController, world: Point) -> ScreenPos {
        let s = controller.camera.world_to_screen(world);
        ScreenPos::new(s.x, s.y)
    }

    #[test]
    fn select_entity_exposes_resize_handles_and_resizes_on_drag() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);

        // Click on users card (40..220 x 40..120).
        let press_pos = to_screen(&controller, Point::new(fx(100.0), fx(80.0)));
        let action = controller.press(press_pos, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(
            action,
            Some(CanvasAction::Select { ref entities, .. }) if entities == &vec![f.users]
        ));
        controller.release(press_pos, &diagram, &filters);

        // Eight resize handles exist for the single selected entity.
        assert_eq!(controller.handles.len(), 8);
        let se = HandleId::Resize {
            target: ResizeTarget::Entity(f.users),
            handle: ResizeHandle::SouthEast,
        };
        assert!(controller.handles.contains(&se));

        // Grab the SouthEast handle at (220, 120) and drag to (280, 160).
        let se_pos = to_screen(&controller, Point::new(fx(220.0), fx(120.0)));
        controller.press(se_pos, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(
            controller.drag,
            DragState::Resize {
                target: ResizeTarget::Entity(e),
                handle: ResizeHandle::SouthEast,
                ..
            } if e == f.users
        ));

        let dragged = to_screen(&controller, Point::new(fx(280.0), fx(160.0)));
        controller.move_pointer(dragged, &diagram, &filters);
        let commit = controller.release(dragged, &diagram, &filters);
        match commit {
            Some(CanvasAction::Resize { target, rect }) => {
                assert_eq!(target, ResizeTarget::Entity(f.users));
                assert_eq!((rect.origin.x, rect.origin.y), (fx(40.0), fx(40.0)));
                assert_eq!((rect.size.w, rect.size.h), (fx(240.0), fx(120.0)));
            }
            other => panic!("expected Resize action, got {other:?}"),
        }
    }

    #[test]
    fn locked_entity_cannot_be_moved_and_has_no_resize_handles() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.visibility.locked.insert(f.users);
        controller.sync(&diagram, &filters);

        let press_pos = to_screen(&controller, Point::new(fx(100.0), fx(80.0)));
        let action = controller.press(press_pos, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(action, Some(CanvasAction::Select { .. })));
        assert!(
            matches!(controller.drag, DragState::None),
            "locked entity must not start a move drag"
        );
        assert!(
            controller.handles.is_empty(),
            "locked entity must not expose resize handles"
        );
    }

    #[test]
    fn collapsed_card_ports_can_connect() {
        let (f, mut diagram) = Fixture::build();
        diagram
            .layout
            .display_modes
            .insert(f.users, DisplayMode::Compact);
        diagram
            .layout
            .display_modes
            .insert(f.orders, DisplayMode::Compact);
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);

        // Collapsed users card is 180x28 at (40, 40): right side anchor is at (220, 54).
        let start = to_screen(&controller, Point::new(fx(220.0), fx(54.0)));
        controller.press(start, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(controller.drag, DragState::Connect { .. }));

        // Collapsed orders card left side anchor is at (360, 54).
        let drop = to_screen(&controller, Point::new(fx(360.0), fx(54.0)));
        controller.move_pointer(drop, &diagram, &filters);
        let action = controller.release(drop, &diagram, &filters);
        match action {
            Some(CanvasAction::ConnectPorts { source, target }) => {
                assert_eq!(source.entity, f.users);
                assert_eq!(source.column, None);
                assert_eq!(source.side, Side::Right);
                assert_eq!(target.entity, f.orders);
                assert_eq!(target.column, None);
                assert_eq!(target.side, Side::Left);
            }
            other => panic!("expected ConnectPorts between collapsed cards, got {other:?}"),
        }
    }

    #[test]
    fn waypoint_insert_handle_inserts_and_commits_waypoint() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);
        controller.set_selection(Vec::new(), vec![f.rel]);

        let insert_handle = controller
            .handles
            .iter()
            .copied()
            .find(|h| matches!(h, HandleId::WaypointInsert { relationship, .. } if *relationship == f.rel))
            .expect("selected relationship exposes WaypointInsert handles");
        let anchor = controller
            .cache
            .handle_bounds(&insert_handle)
            .expect("handle bounds")
            .center();

        let press_pos = to_screen(&controller, anchor);
        controller.press(press_pos, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(controller.drag, DragState::Waypoint { .. }));

        let target = Point::new(fx(290.0), fx(150.0));
        let drag_pos = to_screen(&controller, target);
        controller.move_pointer(drag_pos, &diagram, &filters);
        let action = controller.release(drag_pos, &diagram, &filters);
        match action {
            Some(CanvasAction::SetEdgeWaypoints {
                relationship,
                waypoints,
            }) => {
                assert_eq!(relationship, f.rel);
                assert_eq!(waypoints, vec![target]);
            }
            other => panic!("expected SetEdgeWaypoints, got {other:?}"),
        }
    }

    #[test]
    fn note_select_shift_toggle_drag_preview_and_commit() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.snap.enabled = false;
        controller.sync(&diagram, &filters);

        // Note sits at (40, 260) 160x48. Click inside it at (100, 280).
        let press_pos = to_screen(&controller, Point::new(fx(100.0), fx(280.0)));
        let action = controller.press(press_pos, PointerButton::Primary, mods(), &diagram);
        assert_eq!(
            action,
            Some(CanvasAction::SelectAnnotations {
                notes: vec![f.note],
                areas: Vec::new(),
            })
        );
        assert_eq!(controller.selected_notes(), &[f.note]);
        assert!(matches!(
            controller.drag,
            DragState::MoveNote { id, .. } if id == f.note
        ));

        // Drag note by (+50, +30).
        let drag_pos = to_screen(&controller, Point::new(fx(150.0), fx(310.0)));
        controller.move_pointer(drag_pos, &diagram, &filters);
        let expected_rect = Rect::new(
            Point::new(fx(90.0), fx(290.0)),
            Size::new(fx(160.0), fx(48.0)),
        );
        assert_eq!(
            controller.drag_note_rects.get(&f.note),
            Some(&expected_rect)
        );
        assert_eq!(controller.preview.notes.get(&f.note), Some(&expected_rect));

        // Verify live DrawList reflects the dragged note and its handles.
        let view = crate::scene::SceneView {
            selection: &controller.selection,
            selected_relationships: &controller.selected_relationships,
            hover: controller.hover,
            drag_positions: &controller.drag_positions,
            marquee: controller.marquee,
            connect: controller.connect,
            connect_target: None,
            cursors: Vec::new(),
            filters: &filters,
        };
        let options = SceneOptions {
            visibility: &controller.visibility,
            selected_areas: &controller.selected_areas,
            selected_notes: &controller.selected_notes,
            preview: &controller.preview,
            handles: &controller.handles,
            snap_guides: &controller.snap_guides,
            ..SceneOptions::default()
        };
        let draw_list = crate::scene::build_scene_with_options(
            &diagram,
            &controller.camera,
            crate::testfix::viewport(),
            view,
            &options,
            &mut controller.cache,
        );
        assert_eq!(draw_list.notes.len(), 1);
        assert!(draw_list.notes[0].selected);
        assert!(draw_list.notes[0].dragging);
        assert!((draw_list.notes[0].rect.x - 90.0).abs() < 1e-6);
        assert!((draw_list.notes[0].rect.y - 290.0).abs() < 1e-6);
        let handle_overlays = draw_list
            .overlays
            .iter()
            .filter(|o| {
                matches!(
                    o,
                    crate::draw::OverlayDraw::Handle {
                        handle: HandleId::Resize {
                            target: ResizeTarget::Note(id),
                            ..
                        },
                        ..
                    } if *id == f.note
                )
            })
            .count();
        assert_eq!(handle_overlays, 8);

        // Release commits CanvasAction::MoveNote and clears previews.
        let commit = controller.release(drag_pos, &diagram, &filters);
        assert_eq!(
            commit,
            Some(CanvasAction::MoveNote {
                id: f.note,
                rect: expected_rect,
            })
        );
        assert!(controller.drag_note_rects.is_empty());
        assert!(controller.preview.notes.is_empty());

        // Shift-click toggles the note off.
        let shift = CanvasModifiers {
            shift: true,
            ..CanvasModifiers::default()
        };
        let toggle = controller.press(press_pos, PointerButton::Primary, shift, &diagram);
        assert_eq!(
            toggle,
            Some(CanvasAction::SelectAnnotations {
                notes: Vec::new(),
                areas: Vec::new(),
            })
        );
        assert!(controller.selected_notes().is_empty());
        assert!(controller.handles.is_empty());
    }

    #[test]
    fn note_resize_handle_drag_emits_resize_action_and_clamps_minimum() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);

        // Select the note -> 8 resize handles appear.
        controller.set_selected_notes(vec![f.note]);
        assert_eq!(controller.handles.len(), 8);

        // Grab SouthEast handle of note (40..200 x 260..308) at (200, 308).
        let se_pos = to_screen(&controller, Point::new(fx(200.0), fx(308.0)));
        controller.press(se_pos, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(
            controller.drag,
            DragState::Resize {
                target: ResizeTarget::Note(id),
                handle: ResizeHandle::SouthEast,
                ..
            } if id == f.note
        ));

        // Grow to (260, 360) -> size 220x100.
        let grow_pos = to_screen(&controller, Point::new(fx(260.0), fx(360.0)));
        controller.move_pointer(grow_pos, &diagram, &filters);
        let expected = Rect::new(
            Point::new(fx(40.0), fx(260.0)),
            Size::new(fx(220.0), fx(100.0)),
        );
        assert_eq!(controller.drag_note_rects.get(&f.note), Some(&expected));

        let commit = controller.release(grow_pos, &diagram, &filters);
        assert_eq!(
            commit,
            Some(CanvasAction::Resize {
                target: ResizeTarget::Note(f.note),
                rect: expected,
            })
        );
        assert!(controller.drag_note_rects.is_empty());
    }

    #[test]
    fn area_drag_moves_area_nested_child_area_and_unlocked_members_atomically() {
        let (f, mut diagram) = Fixture::build();
        // Add a third entity inside a nested child area, and lock `orders`.
        let child_entity = EntityId::new(crate::testfix::uuid(60));
        let mut ent = diagram.entities[&f.users].clone();
        ent.id = child_entity;
        ent.name = "invoices".into();
        diagram.entities.insert(child_entity, ent);
        diagram.layout.positions.insert(
            child_entity,
            sqlly_diagram_model::Point {
                x: crate::testfix::px(360.0),
                y: crate::testfix::px(140.0),
            },
        );
        diagram.layout.sizes.insert(
            child_entity,
            sqlly_diagram_model::Size {
                w: crate::testfix::px(160.0),
                h: crate::testfix::px(50.0),
            },
        );

        let child_area = AreaId::new(crate::testfix::uuid(61));
        diagram.areas.insert(
            child_area,
            sqlly_diagram_model::Area {
                id: child_area,
                parent: Some(f.area),
                name: "Billing".into(),
                color: sqlly_diagram_model::Rgba8::NEUTRAL,
                members: vec![child_entity],
                rect: sqlly_diagram_model::Rect {
                    origin: sqlly_diagram_model::Point {
                        x: crate::testfix::px(340.0),
                        y: crate::testfix::px(130.0),
                    },
                    size: sqlly_diagram_model::Size {
                        w: crate::testfix::px(200.0),
                        h: crate::testfix::px(65.0),
                    },
                },
                collapsed: false,
            },
        );

        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.snap.enabled = false;
        // Lock `orders` so it stays put while `users` and `child_entity` move.
        controller.visibility.locked.insert(f.orders);
        controller.sync(&diagram, &filters);

        // Click on open background of `f.area` at (15, 15).
        let press_pos = to_screen(&controller, Point::new(fx(15.0), fx(15.0)));
        let sel = controller.press(press_pos, PointerButton::Primary, mods(), &diagram);
        assert_eq!(
            sel,
            Some(CanvasAction::SelectAnnotations {
                notes: Vec::new(),
                areas: vec![f.area],
            })
        );
        assert_eq!(controller.selected_areas(), &[f.area]);
        assert_eq!(controller.handles.len(), 8);

        // Drag area by (+100, +50).
        let drag_pos = to_screen(&controller, Point::new(fx(115.0), fx(65.0)));
        controller.move_pointer(drag_pos, &diagram, &filters);

        // Live preview maps update atomically for root area, child area, and unlocked members.
        assert_eq!(
            controller.drag_area_rects.get(&f.area),
            Some(&Rect::new(
                Point::new(fx(100.0), fx(50.0)),
                Size::new(fx(620.0), fx(200.0)),
            ))
        );
        assert_eq!(
            controller.drag_area_rects.get(&child_area),
            Some(&Rect::new(
                Point::new(fx(440.0), fx(180.0)),
                Size::new(fx(200.0), fx(65.0)),
            ))
        );
        assert_eq!(
            controller.drag_positions.get(&f.users),
            Some(&Point::new(fx(140.0), fx(90.0)))
        );
        assert_eq!(
            controller.drag_positions.get(&child_entity),
            Some(&Point::new(fx(460.0), fx(190.0)))
        );
        assert!(
            !controller.drag_positions.contains_key(&f.orders),
            "locked member entity must not move"
        );

        let commit = controller.release(drag_pos, &diagram, &filters);
        match commit {
            Some(CanvasAction::MoveArea {
                id,
                rect,
                moved_entities,
                moved_areas,
            }) => {
                assert_eq!(id, f.area);
                assert_eq!(
                    rect,
                    Rect::new(
                        Point::new(fx(100.0), fx(50.0)),
                        Size::new(fx(620.0), fx(200.0)),
                    )
                );
                let ent_map: BTreeMap<EntityId, Point> = moved_entities.into_iter().collect();
                assert_eq!(ent_map.len(), 2);
                assert_eq!(ent_map[&f.users], Point::new(fx(140.0), fx(90.0)));
                assert_eq!(ent_map[&child_entity], Point::new(fx(460.0), fx(190.0)));
                assert_eq!(
                    moved_areas,
                    vec![(
                        child_area,
                        Rect::new(
                            Point::new(fx(440.0), fx(180.0)),
                            Size::new(fx(200.0), fx(65.0)),
                        )
                    )]
                );
            }
            other => panic!("expected MoveArea action, got {other:?}"),
        }
        assert!(controller.drag_area_rects.is_empty());
        assert!(controller.drag_positions.is_empty());
    }

    #[test]
    fn area_resize_handle_drag_emits_resize_action() {
        let (f, diagram) = Fixture::build();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);
        controller.set_selected_areas(vec![f.area]);

        // SouthEast grip of f.area (0..620 x 0..200) sits at (620, 200).
        let se_pos = to_screen(&controller, Point::new(fx(620.0), fx(200.0)));
        controller.press(se_pos, PointerButton::Primary, mods(), &diagram);
        assert!(matches!(
            controller.drag,
            DragState::Resize {
                target: ResizeTarget::Area(id),
                handle: ResizeHandle::SouthEast,
                ..
            } if id == f.area
        ));

        let dragged = to_screen(&controller, Point::new(fx(700.0), fx(250.0)));
        controller.move_pointer(dragged, &diagram, &filters);
        let commit = controller.release(dragged, &diagram, &filters);
        assert_eq!(
            commit,
            Some(CanvasAction::Resize {
                target: ResizeTarget::Area(f.area),
                rect: Rect::new(Point::ORIGIN, Size::new(fx(700.0), fx(250.0))),
            })
        );
    }

    #[test]
    fn area_group_collection_handles_parent_cycles_safely() {
        let (f, mut diagram) = Fixture::build();
        let cycle_area = AreaId::new(crate::testfix::uuid(70));
        diagram.areas.insert(
            cycle_area,
            sqlly_diagram_model::Area {
                id: cycle_area,
                parent: Some(f.area),
                name: "Cycle".into(),
                color: sqlly_diagram_model::Rgba8::NEUTRAL,
                members: vec![f.users],
                rect: diagram.areas[&f.area].rect,
                collapsed: false,
            },
        );
        diagram.areas.get_mut(&f.area).unwrap().parent = Some(cycle_area);

        let (descendants, members) = collect_area_group(&diagram, f.area);
        assert_eq!(descendants, vec![cycle_area]);
        assert!(members.contains(&f.users));
        assert!(members.contains(&f.orders));
    }

    #[test]
    fn select_all_visible_nudge_align_distribute_and_delete() {
        let (f, mut diagram) = Fixture::build();
        // Add a third entity so distribute_selection has 3 cards.
        let third = EntityId::new(crate::testfix::uuid(80));
        let mut ent = diagram.entities[&f.users].clone();
        ent.id = third;
        ent.name = "payments".into();
        diagram.entities.insert(third, ent);
        diagram.layout.positions.insert(
            third,
            sqlly_diagram_model::Point {
                x: crate::testfix::px(600.0),
                y: crate::testfix::px(120.0),
            },
        );
        diagram.layout.sizes.insert(
            third,
            sqlly_diagram_model::Size {
                w: crate::testfix::px(180.0),
                h: crate::testfix::px(80.0),
            },
        );

        let mut filters = ViewFilters::default();
        filters.hidden_entities.push(f.orders);
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);

        // select_all_visible excludes hidden `orders` and its hidden relationship.
        let select_action = controller.select_all_visible(&diagram, &filters);
        match select_action {
            Some(CanvasAction::Select {
                entities,
                relationships,
            }) => {
                assert_eq!(entities.len(), 2);
                assert!(entities.contains(&f.users));
                assert!(entities.contains(&third));
                assert!(!entities.contains(&f.orders));
                assert!(relationships.is_empty());
            }
            other => panic!("expected Select action, got {other:?}"),
        }
        assert_eq!(controller.selected_notes(), &[f.note]);
        assert_eq!(controller.selected_areas(), &[f.area]);

        // delete_selection includes both entities and annotations.
        let deletes = controller.delete_selection();
        assert_eq!(deletes.len(), 2);
        assert!(matches!(deletes[0], CanvasAction::DeleteSelection { .. }));
        assert!(matches!(
            deletes[1],
            CanvasAction::DeleteAnnotations { ref notes, ref areas }
                if notes == &vec![f.note] && areas == &vec![f.area]
        ));

        // Unhide `orders`, select all three entities, test nudge, align, distribute.
        filters.hidden_entities.clear();
        controller.sync(&diagram, &filters);
        controller.set_full_selection(
            vec![f.users, f.orders, third],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        // Zero nudge yields None.
        assert!(
            controller
                .nudge_selection(&diagram, Fixed::ZERO, Fixed::ZERO)
                .is_none()
        );

        // Non-zero nudge moves all three entities by (+10, -5).
        match controller.nudge_selection(&diagram, fx(10.0), fx(-5.0)) {
            Some(CanvasAction::MoveEntities { moves }) => {
                let map: BTreeMap<EntityId, Point> = moves.into_iter().collect();
                assert_eq!(map[&f.users], Point::new(fx(50.0), fx(35.0)));
                assert_eq!(map[&f.orders], Point::new(fx(370.0), fx(35.0)));
                assert_eq!(map[&third], Point::new(fx(610.0), fx(115.0)));
            }
            other => panic!("expected MoveEntities from nudge, got {other:?}"),
        }

        // Align Top lines `third` (y=120) up with `users`/`orders` (y=40).
        match controller.align_selection(&diagram, Align::Top) {
            Some(CanvasAction::MoveEntities { moves }) => {
                assert_eq!(moves, vec![(third, Point::new(fx(600.0), fx(40.0)))]);
            }
            other => panic!("expected MoveEntities from align, got {other:?}"),
        }

        // Distribute Horizontal: x origins are 40, 360, 600 (centers 130, 450, 690).
        // Evenly spaced center for middle `orders` is (130 + 690)/2 = 410 -> x = 320.
        match controller.distribute_selection(&diagram, DistributeAxis::Horizontal) {
            Some(CanvasAction::MoveEntities { moves }) => {
                assert_eq!(moves, vec![(f.orders, Point::new(fx(320.0), fx(40.0)))]);
            }
            other => panic!("expected MoveEntities from distribute, got {other:?}"),
        }

        // Single-note nudge produces MoveNote; single-area nudge produces MoveArea.
        controller.clear_selection();
        assert!(!controller.has_selection());
        controller.set_selected_notes(vec![f.note]);
        assert_eq!(
            controller.nudge_selection(&diagram, fx(5.0), fx(10.0)),
            Some(CanvasAction::MoveNote {
                id: f.note,
                rect: Rect::new(
                    Point::new(fx(45.0), fx(270.0)),
                    Size::new(fx(160.0), fx(48.0))
                ),
            })
        );

        controller.clear_selection();
        controller.set_selected_areas(vec![f.area]);
        match controller.nudge_selection(&diagram, fx(20.0), fx(10.0)) {
            Some(CanvasAction::MoveArea {
                id,
                rect,
                moved_entities,
                ..
            }) => {
                assert_eq!(id, f.area);
                assert_eq!(
                    rect,
                    Rect::new(
                        Point::new(fx(20.0), fx(10.0)),
                        Size::new(fx(620.0), fx(200.0))
                    )
                );
                assert_eq!(moved_entities.len(), 2);
            }
            other => panic!("expected MoveArea from area nudge, got {other:?}"),
        }
    }

    #[test]
    fn entities_in_rect_matches_naive_hits_in_rect_order() {
        let (f, mut diagram) = Fixture::build();
        // Mix a collapsed card and an expanded card so port sizes differ.
        diagram
            .layout
            .display_modes
            .insert(f.orders, DisplayMode::Compact);
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.sync(&diagram, &filters);

        let marquee = Rect::new(
            Point::new(fx(-20.0), fx(-20.0)),
            Size::new(fx(800.0), fx(400.0)),
        );
        let fast = controller.entities_in_rect(marquee);

        let mut naive: Vec<EntityId> = Vec::new();
        for (owner, _) in controller.cache.hits_in_rect(marquee) {
            let entity = match owner {
                HitOwner::Entity(e) | HitOwner::Port(e, _) | HitOwner::CardPort(e, _) => e,
                _ => continue,
            };
            if !naive.contains(&entity) {
                naive.push(entity);
            }
        }
        assert_eq!(fast, naive);
    }
}
