//! DOM event bridge into [`sqlly_diagram_scene::SceneController`] (Spec §9).
//!
//! Translates browser pointer, wheel and keyboard events (represented by
//! platform-neutral structs so the entire mapping is unit-tested natively) into
//! [`SceneController`] calls returning [`Vec<CanvasAction>`].

use sqlly_diagram_geometry::ScreenPos;
use sqlly_diagram_model::{Diagram, ViewFilters};
use sqlly_diagram_scene::{CanvasAction, CanvasModifiers, PointerButton, SceneController};

/// DOM `WheelEvent.deltaMode` constant: deltas are in CSS pixels.
pub const DOM_DELTA_PIXEL: u32 = 0;
/// DOM `WheelEvent.deltaMode` constant: deltas are in text lines.
pub const DOM_DELTA_LINE: u32 = 1;
/// DOM `WheelEvent.deltaMode` constant: deltas are in pages.
pub const DOM_DELTA_PAGE: u32 = 2;

const LINE_HEIGHT_PX: f64 = 16.0;
const PAGE_HEIGHT_PX: f64 = 240.0;
const WHEEL_ZOOM_SENSITIVITY: f64 = 0.002;

/// Keyboard modifier flags from a DOM event.
#[derive(Clone, Copy, Default, PartialEq, Eq, Debug)]
pub struct DomModifiers {
    /// `event.ctrlKey`.
    pub ctrl: bool,
    /// `event.metaKey` (Command on macOS).
    pub meta: bool,
    /// `event.shiftKey`.
    pub shift: bool,
    /// `event.altKey`.
    pub alt: bool,
}

impl DomModifiers {
    /// Maps browser modifiers onto [`CanvasModifiers`].
    #[must_use]
    pub const fn to_canvas_modifiers(self) -> CanvasModifiers {
        CanvasModifiers {
            control: self.ctrl || self.meta,
            shift: self.shift,
            alt: self.alt,
        }
    }
}

/// Canvas-local DOM pointer event (`pointerdown`, `pointermove`, `pointerup`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct DomPointerEvent {
    /// Canvas-local X coordinate in CSS logical pixels.
    pub x: f64,
    /// Canvas-local Y coordinate in CSS logical pixels.
    pub y: f64,
    /// Standard DOM `MouseEvent.button` (`0` = primary, `1` = middle, `2` = secondary).
    pub button: i16,
    /// Active keyboard modifiers.
    pub modifiers: DomModifiers,
}

/// Canvas-local DOM wheel event (`wheel`).
#[derive(Clone, Copy, PartialEq, Debug)]
pub struct DomWheelEvent {
    /// Canvas-local pointer X coordinate in CSS logical pixels.
    pub x: f64,
    /// Canvas-local pointer Y coordinate in CSS logical pixels.
    pub y: f64,
    /// `WheelEvent.deltaX`.
    pub delta_x: f64,
    /// `WheelEvent.deltaY`.
    pub delta_y: f64,
    /// `WheelEvent.deltaMode` (`0` = pixel, `1` = line, `2` = page).
    pub delta_mode: u32,
    /// Active keyboard modifiers.
    pub modifiers: DomModifiers,
}

/// DOM keyboard event (`keydown`).
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct DomKeyEvent {
    /// Standard `KeyboardEvent.key` string (e.g. `"Escape"`, `"Delete"`).
    pub key: String,
    /// Active keyboard modifiers.
    pub modifiers: DomModifiers,
}

/// Browser input event routed through [`dispatch_dom_event`].
#[derive(Clone, PartialEq, Debug)]
pub enum DomEvent {
    /// `pointerdown`.
    PointerDown(DomPointerEvent),
    /// `pointermove`.
    PointerMove(DomPointerEvent),
    /// `pointerup`.
    PointerUp(DomPointerEvent),
    /// `pointercancel`.
    PointerCancel,
    /// `wheel`.
    Wheel(DomWheelEvent),
    /// `keydown`.
    KeyDown(DomKeyEvent),
}

/// Maps a standard DOM `MouseEvent.button` value to [`PointerButton`].
#[must_use]
pub const fn map_pointer_button(dom_button: i16) -> Option<PointerButton> {
    match dom_button {
        0 => Some(PointerButton::Primary),
        1 => Some(PointerButton::Middle),
        2 => Some(PointerButton::Secondary),
        _ => None,
    }
}

/// Dispatches a single [`DomEvent`] to `controller`, returning any resulting
/// [`CanvasAction`]s for the host to stage through its session.
pub fn dispatch_dom_event(
    controller: &mut SceneController,
    event: &DomEvent,
    diagram: &Diagram,
    filters: &ViewFilters,
) -> Vec<CanvasAction> {
    match event {
        DomEvent::PointerDown(ev) => {
            let Some(button) = map_pointer_button(ev.button) else {
                return Vec::new();
            };
            controller
                .press(
                    ScreenPos::new(ev.x, ev.y),
                    button,
                    ev.modifiers.to_canvas_modifiers(),
                    diagram,
                )
                .into_iter()
                .collect()
        }
        DomEvent::PointerMove(ev) => controller
            .move_pointer(ScreenPos::new(ev.x, ev.y), diagram, filters)
            .into_iter()
            .collect(),
        DomEvent::PointerUp(ev) => controller
            .release(ScreenPos::new(ev.x, ev.y), diagram, filters)
            .into_iter()
            .collect(),
        DomEvent::PointerCancel => {
            controller.cancel();
            Vec::new()
        }
        DomEvent::Wheel(ev) => {
            handle_wheel(controller, *ev);
            Vec::new()
        }
        DomEvent::KeyDown(ev) => handle_key_down(controller, ev),
    }
}

fn handle_wheel(controller: &mut SceneController, ev: DomWheelEvent) {
    if !ev.delta_x.is_finite() || !ev.delta_y.is_finite() {
        return;
    }
    let scale = match ev.delta_mode {
        DOM_DELTA_LINE => LINE_HEIGHT_PX,
        DOM_DELTA_PAGE => PAGE_HEIGHT_PX,
        _ => 1.0,
    };
    let dx = ev.delta_x * scale;
    let dy = ev.delta_y * scale;

    if ev.modifiers.ctrl || ev.modifiers.meta {
        let factor = (-dy * WHEEL_ZOOM_SENSITIVITY).exp().clamp(0.5, 2.0);
        controller.zoom_at(ScreenPos::new(ev.x, ev.y), factor);
    } else if ev.modifiers.shift && dx == 0.0 {
        controller.pan_by_screen(-dy, 0.0);
    } else {
        controller.pan_by_screen(-dx, -dy);
    }
}

fn handle_key_down(controller: &mut SceneController, ev: &DomKeyEvent) -> Vec<CanvasAction> {
    match ev.key.as_str() {
        "Escape" => {
            controller.cancel();
            Vec::new()
        }
        "Delete" | "Backspace" => controller.delete_selection(),
        _ => Vec::new(),
    }
}

#[cfg(target_arch = "wasm32")]
impl DomPointerEvent {
    /// Extracts canvas-local coordinates and modifiers from a browser
    /// [`web_sys::PointerEvent`].
    #[must_use]
    pub fn from_web(ev: &web_sys::PointerEvent, rect: &web_sys::DomRect) -> Self {
        Self::from_web_offset(ev, rect.left(), rect.top())
    }

    /// Extracts canvas-local coordinates and modifiers from a browser
    /// [`web_sys::PointerEvent`] using a cached canvas `(left, top)` origin to
    /// avoid synchronous `getBoundingClientRect()` reflows on high-frequency
    /// pointer events.
    #[must_use]
    pub fn from_web_offset(ev: &web_sys::PointerEvent, left: f64, top: f64) -> Self {
        Self {
            x: f64::from(ev.client_x()) - left,
            y: f64::from(ev.client_y()) - top,
            button: ev.button(),
            modifiers: DomModifiers {
                ctrl: ev.ctrl_key(),
                meta: ev.meta_key(),
                shift: ev.shift_key(),
                alt: ev.alt_key(),
            },
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl DomWheelEvent {
    /// Extracts canvas-local coordinates, deltas and modifiers from a browser
    /// [`web_sys::WheelEvent`].
    #[must_use]
    pub fn from_web(ev: &web_sys::WheelEvent, rect: &web_sys::DomRect) -> Self {
        Self::from_web_offset(ev, rect.left(), rect.top())
    }

    /// Extracts canvas-local coordinates, deltas and modifiers from a browser
    /// [`web_sys::WheelEvent`] using a cached canvas `(left, top)` origin.
    #[must_use]
    pub fn from_web_offset(ev: &web_sys::WheelEvent, left: f64, top: f64) -> Self {
        Self {
            x: f64::from(ev.client_x()) - left,
            y: f64::from(ev.client_y()) - top,
            delta_x: ev.delta_x(),
            delta_y: ev.delta_y(),
            delta_mode: ev.delta_mode(),
            modifiers: DomModifiers {
                ctrl: ev.ctrl_key(),
                meta: ev.meta_key(),
                shift: ev.shift_key(),
                alt: ev.alt_key(),
            },
        }
    }
}

#[cfg(target_arch = "wasm32")]
impl DomKeyEvent {
    /// Extracts key name and modifiers from a browser [`web_sys::KeyboardEvent`].
    #[must_use]
    pub fn from_web(ev: &web_sys::KeyboardEvent) -> Self {
        Self {
            key: ev.key(),
            modifiers: DomModifiers {
                ctrl: ev.ctrl_key(),
                meta: ev.meta_key(),
                shift: ev.shift_key(),
                alt: ev.alt_key(),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use sqlly_diagram_geometry::{Fixed, Size};
    use sqlly_diagram_model::{
        Column, ColumnId, Diagram, DiagramId, DiagramLayout, Dialect, Entity, EntityId, EntityKind,
        LogicalPx, NameComparison, Point as ModelPoint, Schema, SchemaId, Size as ModelSize,
        ViewFilters,
    };
    use uuid::Uuid;

    use super::*;

    fn px(v: f64) -> LogicalPx {
        LogicalPx::from_f64(v).expect("in range")
    }

    fn fx(v: f64) -> Fixed {
        Fixed::from_f64(v).expect("in range")
    }

    fn sample_diagram() -> (EntityId, EntityId, Diagram) {
        let diagram_id = DiagramId::new(Uuid::from_u128(100));
        let schema_id = SchemaId::new(Uuid::from_u128(101));
        let users_id = EntityId::new(Uuid::from_u128(102));
        let orders_id = EntityId::new(Uuid::from_u128(103));
        let col_u = ColumnId::new(Uuid::from_u128(104));
        let col_o = ColumnId::new(Uuid::from_u128(105));

        let make_col = |id: ColumnId, name: &str| Column {
            id,
            name: name.to_owned(),
            ordinal: 0,
            normalized_type: "integer".into(),
            raw_type: "int4".into(),
            length: None,
            precision: None,
            scale: None,
            nullable: false,
            default: None,
            generation: None,
            collation: None,
            comment: None,
        };

        let mut diagram = Diagram::new(diagram_id, "web-events-test", Dialect::Postgres);
        diagram.schemas.insert(
            schema_id,
            Schema {
                id: schema_id,
                source: None,
                name: "public".into(),
                comment: None,
                comparison: NameComparison::from_dialect(Dialect::Postgres),
            },
        );
        diagram.entities.insert(
            users_id,
            Entity {
                id: users_id,
                schema: schema_id,
                kind: EntityKind::Table,
                name: "users".into(),
                columns: vec![col_u],
                column_data: BTreeMap::from([(col_u, make_col(col_u, "id"))]),
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );
        diagram.entities.insert(
            orders_id,
            Entity {
                id: orders_id,
                schema: schema_id,
                kind: EntityKind::Table,
                name: "orders".into(),
                columns: vec![col_o],
                column_data: BTreeMap::from([(col_o, make_col(col_o, "id"))]),
                constraints: BTreeMap::new(),
                indexes: BTreeMap::new(),
                comment: None,
                definition: None,
                source_identity: None,
            },
        );
        diagram.layout = DiagramLayout {
            positions: BTreeMap::from([
                (
                    users_id,
                    ModelPoint {
                        x: px(40.0),
                        y: px(40.0),
                    },
                ),
                (
                    orders_id,
                    ModelPoint {
                        x: px(320.0),
                        y: px(40.0),
                    },
                ),
            ]),
            sizes: BTreeMap::from([
                (
                    users_id,
                    ModelSize {
                        w: px(180.0),
                        h: px(80.0),
                    },
                ),
                (
                    orders_id,
                    ModelSize {
                        w: px(180.0),
                        h: px(80.0),
                    },
                ),
            ]),
            display_modes: BTreeMap::new(),
            entity_colors: BTreeMap::new(),
            edge_waypoints: BTreeMap::new(),
            z_order: Vec::new(),
        };
        (users_id, orders_id, diagram)
    }

    #[test]
    fn middle_button_drag_pans_camera() {
        let (_u, _o, diagram) = sample_diagram();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.viewport = Size::new(fx(800.0), fx(600.0));
        controller.sync(&diagram, &filters);

        let pan_before = controller.camera.pan.as_f64();
        let down = DomEvent::PointerDown(DomPointerEvent {
            x: 200.0,
            y: 200.0,
            button: 1, // Middle
            modifiers: DomModifiers::default(),
        });
        let mv = DomEvent::PointerMove(DomPointerEvent {
            x: 260.0,
            y: 230.0,
            button: 1,
            modifiers: DomModifiers::default(),
        });
        let up = DomEvent::PointerUp(DomPointerEvent {
            x: 260.0,
            y: 230.0,
            button: 1,
            modifiers: DomModifiers::default(),
        });

        assert!(dispatch_dom_event(&mut controller, &down, &diagram, &filters).is_empty());
        assert!(dispatch_dom_event(&mut controller, &mv, &diagram, &filters).is_empty());
        assert!(dispatch_dom_event(&mut controller, &up, &diagram, &filters).is_empty());

        let pan_after = controller.camera.pan.as_f64();
        assert!((pan_after.0 - (pan_before.0 - 60.0)).abs() < 0.2);
        assert!((pan_after.1 - (pan_before.1 - 30.0)).abs() < 0.2);
    }

    #[test]
    fn wheel_ctrl_zooms_pointer_centrically_and_plain_wheel_pans() {
        let (_u, _o, diagram) = sample_diagram();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.viewport = Size::new(fx(800.0), fx(600.0));
        controller.sync(&diagram, &filters);

        let anchor = ScreenPos::new(300.0, 200.0);
        let world_before = controller.world_at(anchor).as_f64();
        let zoom_before = controller.camera.zoom;

        // Ctrl + wheel up (negative delta_y) zooms in keeping world point under pointer fixed.
        let zoom_ev = DomEvent::Wheel(DomWheelEvent {
            x: anchor.x,
            y: anchor.y,
            delta_x: 0.0,
            delta_y: -120.0,
            delta_mode: DOM_DELTA_PIXEL,
            modifiers: DomModifiers {
                ctrl: true,
                ..DomModifiers::default()
            },
        });
        dispatch_dom_event(&mut controller, &zoom_ev, &diagram, &filters);
        assert!(controller.camera.zoom > zoom_before);
        let world_after = controller.world_at(anchor).as_f64();
        assert!(
            (world_after.0 - world_before.0).abs() < 1.0
                && (world_after.1 - world_before.1).abs() < 1.0,
            "pointer-centric zoom must preserve world point under cursor"
        );

        // Plain wheel pans the camera.
        let pan_before = controller.camera.pan.as_f64();
        let pan_ev = DomEvent::Wheel(DomWheelEvent {
            x: anchor.x,
            y: anchor.y,
            delta_x: 10.0,
            delta_y: 20.0,
            delta_mode: DOM_DELTA_PIXEL,
            modifiers: DomModifiers::default(),
        });
        dispatch_dom_event(&mut controller, &pan_ev, &diagram, &filters);
        let pan_after = controller.camera.pan.as_f64();
        assert!(pan_after.0 > pan_before.0);
        assert!(pan_after.1 > pan_before.1);
    }

    #[test]
    fn pointer_select_drag_and_cancel() {
        let (users_id, orders_id, diagram) = sample_diagram();
        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.viewport = Size::new(fx(800.0), fx(600.0));
        controller.sync(&diagram, &filters);

        // Click + drag `users` card (40..220 x 40..120) by (+50, +30).
        let down = DomEvent::PointerDown(DomPointerEvent {
            x: 100.0,
            y: 80.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        let actions = dispatch_dom_event(&mut controller, &down, &diagram, &filters);
        assert_eq!(
            actions,
            vec![CanvasAction::Select {
                entities: vec![users_id],
                relationships: Vec::new(),
            }]
        );

        let mv = DomEvent::PointerMove(DomPointerEvent {
            x: 150.0,
            y: 110.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        assert!(dispatch_dom_event(&mut controller, &mv, &diagram, &filters).is_empty());

        let up = DomEvent::PointerUp(DomPointerEvent {
            x: 150.0,
            y: 110.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        let release_actions = dispatch_dom_event(&mut controller, &up, &diagram, &filters);
        assert!(matches!(
            release_actions.as_slice(),
            [CanvasAction::MoveEntities { moves }]
                if moves.len() == 1 && moves[0].0 == users_id
        ));

        // Shift+click adds `orders` to selection.
        let shift_click = DomEvent::PointerDown(DomPointerEvent {
            x: 380.0,
            y: 80.0,
            button: 0,
            modifiers: DomModifiers {
                shift: true,
                ..DomModifiers::default()
            },
        });
        let shift_actions = dispatch_dom_event(&mut controller, &shift_click, &diagram, &filters);
        assert_eq!(
            shift_actions,
            vec![CanvasAction::Select {
                entities: vec![users_id, orders_id],
                relationships: Vec::new(),
            }]
        );

        // Delete key produces DeleteSelection for both entities.
        let del = DomEvent::KeyDown(DomKeyEvent {
            key: "Delete".to_owned(),
            modifiers: DomModifiers::default(),
        });
        let del_actions = dispatch_dom_event(&mut controller, &del, &diagram, &filters);
        assert_eq!(
            del_actions,
            vec![CanvasAction::DeleteSelection {
                entities: vec![users_id, orders_id],
                relationships: Vec::new(),
            }]
        );

        // Start a drag and cancel via PointerCancel -> release emits nothing.
        let down2 = DomEvent::PointerDown(DomPointerEvent {
            x: 100.0,
            y: 80.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        dispatch_dom_event(&mut controller, &down2, &diagram, &filters);
        dispatch_dom_event(&mut controller, &mv, &diagram, &filters);
        dispatch_dom_event(
            &mut controller,
            &DomEvent::PointerCancel,
            &diagram,
            &filters,
        );
        assert!(dispatch_dom_event(&mut controller, &up, &diagram, &filters).is_empty());
    }

    #[test]
    fn note_and_area_select_drag_and_delete() {
        use sqlly_diagram_model::{
            Area, AreaId, Note, NoteId, NoteStyle, Rect as ModelRect, Rgba8,
        };

        let (users_id, _orders_id, mut diagram) = sample_diagram();
        let area_id = AreaId::new(Uuid::from_u128(201));
        let note_id = NoteId::new(Uuid::from_u128(202));

        // Area wraps `users` (40..220 x 40..120) with generous padding so we
        // have clear hit space at (20, 20) inside the area fill.
        diagram.areas.insert(
            area_id,
            Area {
                id: area_id,
                parent: None,
                name: "Core".into(),
                color: Rgba8::NEUTRAL,
                members: vec![users_id],
                rect: ModelRect {
                    origin: ModelPoint {
                        x: px(10.0),
                        y: px(10.0),
                    },
                    size: ModelSize {
                        w: px(250.0),
                        h: px(160.0),
                    },
                },
                collapsed: false,
            },
        );
        // Standalone note placed away from cards and areas (40..200 x 260..340).
        diagram.notes.insert(
            note_id,
            Note {
                id: note_id,
                text: "Audit note".into(),
                anchor: None,
                style: NoteStyle::default(),
                rect: ModelRect {
                    origin: ModelPoint {
                        x: px(40.0),
                        y: px(260.0),
                    },
                    size: ModelSize {
                        w: px(160.0),
                        h: px(80.0),
                    },
                },
            },
        );

        let filters = ViewFilters::default();
        let mut controller = SceneController::new();
        controller.viewport = Size::new(fx(800.0), fx(600.0));
        controller.sync(&diagram, &filters);

        // 1. Click + drag note -> SelectAnnotations then MoveNote.
        let note_down = DomEvent::PointerDown(DomPointerEvent {
            x: 100.0,
            y: 300.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        assert_eq!(
            dispatch_dom_event(&mut controller, &note_down, &diagram, &filters),
            vec![CanvasAction::SelectAnnotations {
                notes: vec![note_id],
                areas: Vec::new(),
            }]
        );
        assert_eq!(controller.selected_notes(), &[note_id]);

        let note_mv = DomEvent::PointerMove(DomPointerEvent {
            x: 140.0,
            y: 325.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        assert!(dispatch_dom_event(&mut controller, &note_mv, &diagram, &filters).is_empty());

        let note_up = DomEvent::PointerUp(DomPointerEvent {
            x: 140.0,
            y: 325.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        let note_release = dispatch_dom_event(&mut controller, &note_up, &diagram, &filters);
        assert!(
            matches!(
                note_release.as_slice(),
                [CanvasAction::MoveNote { id, rect }]
                    if *id == note_id
                        && rect.origin.x == fx(80.0)
                        && rect.origin.y == fx(285.0)
            ),
            "expected MoveNote(+40, +25), got {note_release:?}"
        );

        // Delete key with note selected emits DeleteAnnotations.
        let del = DomEvent::KeyDown(DomKeyEvent {
            key: "Delete".to_owned(),
            modifiers: DomModifiers::default(),
        });
        assert_eq!(
            dispatch_dom_event(&mut controller, &del, &diagram, &filters),
            vec![CanvasAction::DeleteAnnotations {
                notes: vec![note_id],
                areas: Vec::new(),
            }]
        );

        // 2. Click + drag area -> SelectAnnotations then atomic MoveArea including `users`.
        let area_down = DomEvent::PointerDown(DomPointerEvent {
            x: 20.0,
            y: 20.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        assert_eq!(
            dispatch_dom_event(&mut controller, &area_down, &diagram, &filters),
            vec![CanvasAction::SelectAnnotations {
                notes: Vec::new(),
                areas: vec![area_id],
            }]
        );
        assert_eq!(controller.selected_areas(), &[area_id]);

        let area_mv = DomEvent::PointerMove(DomPointerEvent {
            x: 50.0,
            y: 40.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        assert!(dispatch_dom_event(&mut controller, &area_mv, &diagram, &filters).is_empty());

        let area_up = DomEvent::PointerUp(DomPointerEvent {
            x: 50.0,
            y: 40.0,
            button: 0,
            modifiers: DomModifiers::default(),
        });
        let area_release = dispatch_dom_event(&mut controller, &area_up, &diagram, &filters);
        assert!(
            matches!(
                area_release.as_slice(),
                [CanvasAction::MoveArea {
                    id,
                    rect,
                    moved_entities,
                    moved_areas,
                }] if *id == area_id
                    && rect.origin.x == fx(40.0)
                    && rect.origin.y == fx(30.0)
                    && moved_entities.len() == 1
                    && moved_entities[0].0 == users_id
                    && moved_areas.is_empty()
            ),
            "expected MoveArea(+30, +20) with member users, got {area_release:?}"
        );

        // 3. Shift-click note to combine note + area selection, then Backspace deletes both.
        let shift_note = DomEvent::PointerDown(DomPointerEvent {
            x: 100.0,
            y: 300.0,
            button: 0,
            modifiers: DomModifiers {
                shift: true,
                ..DomModifiers::default()
            },
        });
        assert_eq!(
            dispatch_dom_event(&mut controller, &shift_note, &diagram, &filters),
            vec![CanvasAction::SelectAnnotations {
                notes: vec![note_id],
                areas: vec![area_id],
            }]
        );

        let backspace = DomEvent::KeyDown(DomKeyEvent {
            key: "Backspace".to_owned(),
            modifiers: DomModifiers::default(),
        });
        assert_eq!(
            dispatch_dom_event(&mut controller, &backspace, &diagram, &filters),
            vec![CanvasAction::DeleteAnnotations {
                notes: vec![note_id],
                areas: vec![area_id],
            }]
        );
    }
}
