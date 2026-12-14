//! Windowed tests of the `DiagramCanvas` (sqlly-diagram-ui-gpui): camera
//! clamping through the geometry camera, hit-test routing to staged
//! commands, and a render smoke over a small fixture diagram.
//!
//! Follows the repo's windowed-test rules: the component theme is installed
//! first (`ensure_components_initialized`), the view opens through
//! `add_window_view`, and the canvas handles its own focus.

use gpui::{AppContext as _, Modifiers, MouseButton, point, px};
use sqlly_diagram_client::{DiagramSession, SessionConfig};
use sqlly_diagram_engine::Reducer;
use sqlly_diagram_geometry::{MAX_ZOOM, MIN_ZOOM};
use sqlly_diagram_model::{
    ActorId, Cardinality, Column, Diagram, DiagramId, DiagramLayout, Dialect, Entity, EntityId,
    EntityKind, Point as ModelPoint, Provenance, Relationship, RelationshipId, RelationshipKind,
    Schema, SchemaId, Size as ModelSize,
};
use sqlly_diagram_protocol::wire;
use sqlly_diagram_ui_gpui::canvas::DiagramCanvas;
use std::collections::BTreeMap;

fn uuid(n: u128) -> uuid::Uuid {
    uuid::Uuid::from_u128(n)
}

fn ensure_components_initialized(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| {
        if cx.try_global::<gpui_component::Theme>().is_none() {
            gpui_component::init(cx);
        }
    });
}

/// Two entities (users, orders) with an FK edge, laid out at known world
/// coordinates: users (40,40) and orders (360,40), both 180x80.
fn fixture_diagram() -> Diagram {
    let schema_id = SchemaId::new(uuid(2));
    let users_id = sqlly_diagram_model::ColumnId::new(uuid(5));
    let users_email = sqlly_diagram_model::ColumnId::new(uuid(6));
    let orders_id = sqlly_diagram_model::ColumnId::new(uuid(7));
    let orders_user = sqlly_diagram_model::ColumnId::new(uuid(8));
    let users = EntityId::new(uuid(3));
    let orders = EntityId::new(uuid(4));
    let column = |id: sqlly_diagram_model::ColumnId, name: &str, nullable: bool| Column {
        id,
        name: name.to_owned(),
        ordinal: 0,
        normalized_type: "integer".into(),
        raw_type: "int4".into(),
        length: None,
        precision: None,
        scale: None,
        nullable,
        default: None,
        generation: None,
        collation: None,
        comment: None,
    };
    let entity =
        |id: sqlly_diagram_model::EntityId,
         name: &str,
         columns: &[(sqlly_diagram_model::ColumnId, &str, bool)]| Entity {
            id,
            schema: schema_id,
            kind: EntityKind::Table,
            name: name.to_owned(),
            columns: columns.iter().map(|(id, _, _)| *id).collect(),
            column_data: columns
                .iter()
                .map(|(id, name, nullable)| (*id, column(*id, name, *nullable)))
                .collect(),
            constraints: BTreeMap::new(),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        };
    let relationship = Relationship {
        id: RelationshipId::new(uuid(9)),
        source_entity: orders,
        target_entity: users,
        column_pairs: vec![(orders_user, users_id)],
        kind: RelationshipKind::ForeignKey,
        cardinality: Cardinality::OneToMany,
        on_delete: None,
        on_update: None,
        provenance: Provenance::UserCreated,
        constraint_name: None,
    };
    let mut diagram = Diagram::new(DiagramId::new(uuid(1)), "fixture", Dialect::Postgres);
    diagram.schemas.insert(
        schema_id,
        Schema {
            id: schema_id,
            source: None,
            name: "public".into(),
            comment: None,
            comparison: sqlly_diagram_model::NameComparison::from_dialect(Dialect::Postgres),
        },
    );
    diagram.entities.insert(
        users,
        entity(
            users,
            "users",
            &[(users_id, "id", false), (users_email, "email", true)],
        ),
    );
    diagram.entities.insert(
        orders,
        entity(
            orders,
            "orders",
            &[(orders_id, "id", false), (orders_user, "user_id", true)],
        ),
    );
    diagram
        .relationships
        .insert(RelationshipId::new(uuid(9)), relationship);
    diagram.layout = DiagramLayout {
        positions: BTreeMap::from([
            (
                users,
                ModelPoint {
                    x: px_fixed(40.0),
                    y: px_fixed(40.0),
                },
            ),
            (
                orders,
                ModelPoint {
                    x: px_fixed(360.0),
                    y: px_fixed(40.0),
                },
            ),
        ]),
        sizes: BTreeMap::from([
            (
                users,
                ModelSize {
                    w: px_fixed(180.0),
                    h: px_fixed(80.0),
                },
            ),
            (
                orders,
                ModelSize {
                    w: px_fixed(180.0),
                    h: px_fixed(80.0),
                },
            ),
        ]),
        display_modes: BTreeMap::new(),
        entity_colors: BTreeMap::new(),
        edge_waypoints: BTreeMap::new(),
        z_order: Vec::new(),
    };
    diagram
}

fn px_fixed(v: f64) -> sqlly_diagram_model::LogicalPx {
    sqlly_diagram_model::LogicalPx::from_f64(v).expect("in range")
}

/// An `OpenRoomResponse` opening the fixture at revision 0.
fn response_open() -> wire::OpenRoomResponse {
    wire::OpenRoomResponse {
        session_id: uuid(500).as_bytes().to_vec(),
        revision: 0,
        protocol_minor: sqlly_diagram_protocol::PROTOCOL_MINOR,
        snapshot_required: false,
        capability_mask: DiagramSession::requested_capabilities(),
        role: wire::SessionRole::Editor as i32,
        color_rgba: 0xE548_4DFF,
    }
}

/// A single-shot snapshot carrying the fixture diagram.
fn snapshot_response(diagram: &Diagram) -> wire::SnapshotResponse {
    let document = wire::Document::try_from(diagram).expect("fixture encodes");
    let bytes = {
        use prost::Message as _;
        document.encode_to_vec()
    };
    wire::SnapshotResponse {
        revision: 0,
        sha256: Vec::new(),
        payload: Some(wire::snapshot_response::Payload::Document(bytes)),
    }
}

/// Opens a window with a `DiagramCanvas` over an open session carrying the
/// fixture diagram.
fn open_canvas(
    cx: &mut gpui::TestAppContext,
) -> (gpui::Entity<DiagramCanvas>, &mut gpui::VisualTestContext) {
    ensure_components_initialized(cx);
    let (canvas, cx) = cx.add_window_view(|window, cx| {
        let mut session = DiagramSession::new(
            ActorId::new(uuid(100)),
            "ana",
            Box::new(Reducer),
            SessionConfig::default(),
        );
        let _ = session.connect_request(DiagramId::new(uuid(1)));
        session.open_room(response_open()).expect("opens");
        session
            .apply_snapshot(&snapshot_response(&fixture_diagram()))
            .expect("fixture snapshot applies");
        let session = cx.new(|_| session);
        DiagramCanvas::new(session, window, cx)
    });
    cx.run_until_parked();
    (canvas, cx)
}

/// The window position of a canvas-local point.
fn at_window(
    canvas: &gpui::Entity<DiagramCanvas>,
    cx: &gpui::VisualTestContext,
    x: f64,
    y: f64,
) -> gpui::Point<gpui::Pixels> {
    let bounds = canvas
        .read_with(cx, |canvas, _| canvas.canvas_bounds())
        .expect("canvas was painted");
    point(
        bounds.origin.x + px(x as f32),
        bounds.origin.y + px(y as f32),
    )
}

#[gpui::test]
fn render_smoke_shows_fixture_cards_and_edge(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    canvas.read_with(cx, |canvas, _| {
        let build = canvas.last_build();
        assert_eq!(build.cards.len(), 2, "both fixture entities draw");
        assert_eq!(build.edges.len(), 1, "the FK edge draws");
        assert_eq!(build.ports.len(), 8, "two ports per column row, four rows");
        let titles: Vec<&str> = build
            .cards
            .iter()
            .map(|c| c.title.content.as_str())
            .collect();
        assert!(titles.contains(&"users") && titles.contains(&"orders"));
    });
}

#[gpui::test]
fn camera_zoom_clamps_through_the_geometry_camera(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    // Zoom way in: clamped at MAX_ZOOM.
    canvas.update(cx, |canvas, cx| canvas.zoom_step(1000.0, cx));
    assert_eq!(canvas.read_with(cx, |c, _| c.zoom()), MAX_ZOOM);
    // Zoom way out: clamped at MIN_ZOOM.
    canvas.update(cx, |canvas, cx| canvas.zoom_step(1.0 / 10_000.0, cx));
    assert_eq!(canvas.read_with(cx, |c, _| c.zoom()), MIN_ZOOM);
    // The clamped value lands in the PersonalView camera (local view state).
    let stored = canvas.read_with(cx, |c, cx| {
        c.session()
            .read_with(cx, |session, _| session.view().camera.zoom)
    });
    assert_eq!(stored, MIN_ZOOM);
    // Reset returns to 1:1.
    canvas.update(cx, |canvas, cx| canvas.reset_zoom(cx));
    assert_eq!(canvas.read_with(cx, |c, _| c.zoom()), 1.0);
}

#[gpui::test]
fn press_on_a_port_drag_and_drop_stages_a_relationship(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    // The users card's row-0 (`id`) right port: world (220, 84) at 1:1.
    let start = at_window(&canvas, cx, 220.0, 84.0);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    // Drop on the orders card's row-0 left port: world (360, 84).
    let drop = at_window(&canvas, cx, 360.0, 84.0);
    cx.simulate_mouse_move(drop, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(drop, MouseButton::Left, Modifiers::none());
    let (pending, relationships) = canvas.read_with(cx, |c, cx| {
        c.session().read_with(cx, |session, _| {
            (
                session.pending().len(),
                session.optimistic().relationships.len(),
            )
        })
    });
    assert_eq!(pending, 1, "the connect staged one batch");
    assert_eq!(
        relationships, 2,
        "the fixture edge plus the new one (optimistic)"
    );
}

#[gpui::test]
fn press_on_a_card_drag_stages_move_entities(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    // Press inside the users card (40..220 x 40..120), drag +50/+30.
    let start = at_window(&canvas, cx, 100.0, 60.0);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    let moved = at_window(&canvas, cx, 150.0, 90.0);
    cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(moved, MouseButton::Left, Modifiers::none());
    let (pending, users_position) = canvas.read_with(cx, |c, cx| {
        let users = EntityId::new(uuid(3));
        c.session().read_with(cx, |session, _| {
            (
                session.pending().len(),
                session
                    .optimistic()
                    .layout
                    .positions
                    .get(&users)
                    .map(|p| (p.x.0, p.y.0)),
            )
        })
    });
    assert_eq!(pending, 1, "one MoveEntities batch");
    let (x, y) = users_position.expect("users still present");
    assert_eq!(
        (x, y),
        (90 * 16, 70 * 16),
        "position moved +50/+30 in 1/16-px units"
    );
}

#[gpui::test]
fn escape_cancels_a_drag_without_staging(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    let start = at_window(&canvas, cx, 100.0, 60.0);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    let moved = at_window(&canvas, cx, 160.0, 160.0);
    cx.simulate_mouse_move(moved, MouseButton::Left, Modifiers::none());
    // The mouse-down focused the canvas; Esc cancels the drag.
    cx.simulate_keystrokes("escape");
    cx.simulate_mouse_up(moved, MouseButton::Left, Modifiers::none());
    let pending = canvas.read_with(cx, |c, cx| {
        c.session()
            .read_with(cx, |session, _| session.pending().len())
    });
    assert_eq!(pending, 0, "a cancelled drag stages nothing");
}

#[gpui::test]
fn delete_stages_cascading_deletes_for_the_selection(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    // Click the users card (press + release, no move) to select it.
    let at = at_window(&canvas, cx, 100.0, 60.0);
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());
    // Delete removes the entity (and the fixture edge cascades with it).
    cx.simulate_keystrokes("delete");
    let (pending, entities, relationships) = canvas.read_with(cx, |c, cx| {
        c.session().read_with(cx, |session, _| {
            (
                session.pending().len(),
                session.optimistic().entities.len(),
                session.optimistic().relationships.len(),
            )
        })
    });
    assert_eq!(pending, 1, "one delete batch");
    assert_eq!(
        (entities, relationships),
        (1, 0),
        "users and its edge are gone (optimistic)"
    );
}

#[gpui::test]
fn marquee_selects_both_fixture_entities(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    // Band from empty space (700, 500) over both cards.
    let start = at_window(&canvas, cx, 700.0, 500.0);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    let corner = at_window(&canvas, cx, 0.0, 0.0);
    cx.simulate_mouse_move(corner, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(corner, MouseButton::Left, Modifiers::none());
    let selection = canvas.read_with(cx, |c, cx| {
        c.session()
            .read_with(cx, |session, _| session.view().selection.clone())
    });
    assert_eq!(selection.len(), 2, "both fixture entities land in the band");
}

#[gpui::test]
fn relationship_mode_drag_from_card_stages_logical_relationship(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    canvas.update(cx, |c, cx| c.set_relationship_mode(true, cx));
    assert!(canvas.read_with(cx, |c, _| c.relationship_mode()));

    // Drag from the body of `users` (100, 60) to the `orders` left port (360, 84).
    let start = at_window(&canvas, cx, 100.0, 60.0);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::none());
    let drop = at_window(&canvas, cx, 360.0, 84.0);
    cx.simulate_mouse_move(drop, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(drop, MouseButton::Left, Modifiers::none());

    let logical_count = canvas.read_with(cx, |c, cx| {
        c.session().read_with(cx, |session, _| {
            session
                .optimistic()
                .relationships
                .values()
                .filter(|r| r.kind == RelationshipKind::Logical && r.column_pairs.is_empty())
                .count()
        })
    });
    assert_eq!(
        logical_count, 1,
        "card-anchor connect creates a Logical relationship with no column pairs"
    );
}

#[gpui::test]
fn minimap_toggle_and_click_to_pan_updates_camera(cx: &mut gpui::TestAppContext) {
    use sqlly_diagram_geometry::ScreenPos;

    let (canvas, cx) = open_canvas(cx);
    assert!(canvas.read_with(cx, |c, cx| c.minimap_visible(cx)));

    canvas.update(cx, |c, cx| c.toggle_minimap(cx));
    assert!(!canvas.read_with(cx, |c, cx| c.minimap_visible(cx)));

    canvas.update(cx, |c, cx| c.toggle_minimap(cx));
    assert!(canvas.read_with(cx, |c, cx| c.minimap_visible(cx)));

    let zoom_before = canvas.read_with(cx, |c, _| c.zoom());
    let pan_before = canvas.read_with(cx, |c, _| c.camera_pan());

    let panned = canvas.update(cx, |c, cx| c.minimap_click(ScreenPos::new(140.0, 80.0), cx));
    assert!(panned, "clicking inside the minimap updates camera");
    assert_eq!(
        canvas.read_with(cx, |c, _| c.zoom()),
        zoom_before,
        "minimap click preserves zoom"
    );
    assert_ne!(
        canvas.read_with(cx, |c, _| c.camera_pan()),
        pan_before,
        "minimap click panned the camera"
    );
}

#[gpui::test]
fn focus_entity_centers_camera_and_shortcuts_nudge_and_duplicate(cx: &mut gpui::TestAppContext) {
    let (canvas, cx) = open_canvas(cx);
    let orders = EntityId::new(uuid(4));

    let pan_before = canvas.read_with(cx, |c, _| c.camera_pan());
    canvas.update(cx, |c, cx| c.focus_entity(orders, cx));
    assert_ne!(
        canvas.read_with(cx, |c, _| c.camera_pan()),
        pan_before,
        "focus_entity panned camera to center on orders"
    );

    // Fit camera and let the frame repaint before clicking `users`.
    canvas.update(cx, |c, cx| {
        c.fit_to_content(cx);
        cx.notify();
    });
    cx.run_until_parked();
    let users = EntityId::new(uuid(3));
    let before_x = canvas.read_with(cx, |c, cx| {
        c.session().read(cx).optimistic().layout.positions[&users]
            .x
            .0
    });
    // Click users to focus canvas & select it cleanly.
    let (card_x, card_y) = canvas.read_with(cx, |c, _| {
        let card = c
            .last_build()
            .cards
            .iter()
            .find(|card| card.title.content == "users")
            .expect("users card");
        (card.frame.x + 20.0, card.frame.y + 15.0)
    });
    let at = at_window(&canvas, cx, card_x, card_y);
    cx.simulate_mouse_down(at, MouseButton::Left, Modifiers::none());
    cx.simulate_mouse_up(at, MouseButton::Left, Modifiers::none());

    cx.simulate_keystrokes("right");
    let after_x = canvas.read_with(cx, |c, cx| {
        c.session().read(cx).optimistic().layout.positions[&users]
            .x
            .0
    });
    assert!(after_x > before_x, "right arrow nudged selected entity");

    // Duplicate selection via Canvas method.
    let duplicated = canvas.update(cx, |c, cx| c.duplicate_selection(cx));
    assert!(duplicated);
    let count = canvas.read_with(cx, |c, cx| c.session().read(cx).optimistic().entities.len());
    assert_eq!(count, 3, "duplicated selected entity");
}
