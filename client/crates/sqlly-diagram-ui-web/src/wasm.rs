//! `wasm_bindgen` browser smoke-test harness for SQLLY Diagram Studio
//! (Spec §§3.1, 9, 14).
//!
//! [`DiagramWebCanvas`] binds an HTML `<canvas>` element to a
//! [`SceneController`], renders the current [`Diagram`] via
//! [`sqlly_diagram_scene::SceneCache`],
//! [`sqlly_diagram_scene::build_scene_with_options`], and [`crate::canvas2d`],
//! routes DOM pointer/wheel/keyboard events through
//! [`crate::events::dispatch_dom_event`], and exposes connection hooks for
//! [`BrowserWsTransport`] and [`BrowserGrpcWebClient`].

use std::collections::BTreeMap;

use sqlly_diagram_client::DiagramSession;
use sqlly_diagram_geometry::{Fixed, Size};
use sqlly_diagram_model::{
    Cardinality, Column, ColumnId, Constraint, ConstraintId, ConstraintKind, Diagram, DiagramId,
    DiagramLayout, Dialect, Entity, EntityId, EntityKind, LogicalPx, NameComparison,
    Point as ModelPoint, Provenance, Relationship, RelationshipId, RelationshipKind, Schema,
    SchemaId, Size as ModelSize, ViewFilters,
};
use sqlly_diagram_protocol::{PROTOCOL_MAJOR, PROTOCOL_MINOR, wire};
use sqlly_diagram_scene::{
    DragState, SceneController, SceneOptions, SceneView, build_scene_with_options,
};
use sqlly_diagram_transport_remote::wasm::{BrowserGrpcWebClient, BrowserWsTransport};
use sqlly_diagram_transport_remote::{DiagramTransport, OpenRoom};
use uuid::Uuid;
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{CanvasRenderingContext2d, HtmlCanvasElement};

use crate::canvas2d::execute_draw_list_on_canvas2d;
use crate::events::{DomEvent, DomKeyEvent, DomPointerEvent, DomWheelEvent, dispatch_dom_event};

/// Browser `<canvas>` controller and remote-transport smoke harness.
#[wasm_bindgen]
pub struct DiagramWebCanvas {
    canvas: HtmlCanvasElement,
    ctx: CanvasRenderingContext2d,
    controller: SceneController,
    diagram: Diagram,
    filters: ViewFilters,
    dpr: f64,
    /// Cached `(left, top, width, height)` bounding rect so high-frequency
    /// `pointermove` and `wheel` handlers never trigger synchronous DOM layout.
    cached_rect: (f64, f64, f64, f64),
    rect_dirty: bool,
    ws_transport: Option<BrowserWsTransport>,
    grpc_client: Option<BrowserGrpcWebClient>,
}

#[wasm_bindgen]
impl DiagramWebCanvas {
    /// Creates a new [`DiagramWebCanvas`] bound to an HTML `<canvas>` element.
    #[wasm_bindgen(constructor)]
    pub fn new(canvas: HtmlCanvasElement) -> Result<DiagramWebCanvas, JsValue> {
        let ctx_val = canvas
            .get_context("2d")?
            .ok_or_else(|| JsValue::from_str("canvas.getContext(\"2d\") returned null"))?;
        let ctx = ctx_val
            .dyn_into::<CanvasRenderingContext2d>()
            .map_err(|_| JsValue::from_str("expected CanvasRenderingContext2d"))?;

        let dpr = web_sys::window()
            .map(|w| w.device_pixel_ratio())
            .filter(|r| r.is_finite() && *r > 0.0)
            .unwrap_or(1.0);

        let rect = canvas.get_bounding_client_rect();
        let logical_w = if rect.width() > 0.0 {
            rect.width()
        } else {
            f64::from(canvas.width().max(1)) / dpr
        };
        let logical_h = if rect.height() > 0.0 {
            rect.height()
        } else {
            f64::from(canvas.height().max(1)) / dpr
        };
        let cached_rect = (rect.left(), rect.top(), logical_w, logical_h);

        let mut controller = SceneController::new();
        controller.viewport = logical_size(logical_w, logical_h);

        let diagram = Diagram::new(
            DiagramId::new(Uuid::from_u128(0)),
            "untitled",
            Dialect::Postgres,
        );

        Ok(DiagramWebCanvas {
            canvas,
            ctx,
            controller,
            diagram,
            filters: ViewFilters::default(),
            dpr,
            cached_rect,
            rect_dirty: false,
            ws_transport: None,
            grpc_client: None,
        })
    }

    fn cached_origin(&mut self) -> (f64, f64) {
        if self.rect_dirty {
            let rect = self.canvas.get_bounding_client_rect();
            self.cached_rect = (
                rect.left(),
                rect.top(),
                rect.width().max(1.0),
                rect.height().max(1.0),
            );
            self.rect_dirty = false;
        }
        (self.cached_rect.0, self.cached_rect.1)
    }

    /// Updates the canvas backing-store dimensions and logical viewport size.
    pub fn resize(&mut self, logical_width: f64, logical_height: f64, dpr: f64) {
        let safe_dpr = if dpr.is_finite() && dpr > 0.0 {
            dpr
        } else {
            1.0
        };
        let w = logical_width.max(1.0);
        let h = logical_height.max(1.0);
        self.dpr = safe_dpr;
        self.canvas.set_width((w * safe_dpr).round() as u32);
        self.canvas.set_height((h * safe_dpr).round() as u32);
        self.controller.viewport = logical_size(w, h);
        self.cached_rect.2 = w;
        self.cached_rect.3 = h;
        self.rect_dirty = true;
    }

    /// Loads a built-in two-table (`users` / `orders`) demo diagram for smoke
    /// testing and renders it immediately.
    pub fn load_demo_diagram(&mut self) -> Result<usize, JsValue> {
        self.diagram = demo_diagram();
        self.render()
    }

    /// Loads a serialized [`Diagram`] JSON document and renders it immediately.
    pub fn load_diagram_json(&mut self, json: &str) -> Result<usize, JsValue> {
        let diagram: Diagram = serde_json::from_str(json)
            .map_err(|err| JsValue::from_str(&format!("invalid diagram JSON: {err}")))?;
        self.diagram = diagram;
        self.render()
    }

    /// Builds the scene via [`sqlly_diagram_scene::SceneCache`] +
    /// [`build_scene_with_options`] and executes it directly onto the bound
    /// `<canvas>` with state deduplication. Returns the number of draw commands
    /// executed.
    pub fn render(&mut self) -> Result<usize, JsValue> {
        let view = SceneView {
            selection: &self.controller.selection,
            selected_relationships: &self.controller.selected_relationships,
            hover: self.controller.hover,
            drag_positions: &self.controller.drag_positions,
            marquee: self.controller.marquee,
            connect: self.controller.connect,
            connect_target: None,
            cursors: Vec::new(),
            filters: &self.filters,
        };
        let options = SceneOptions {
            visibility: &self.controller.visibility,
            selected_areas: &self.controller.selected_areas,
            selected_notes: &self.controller.selected_notes,
            preview: &self.controller.preview,
            handles: &self.controller.handles,
            snap_guides: &self.controller.snap_guides,
            remote_selections: &[],
            remote_drags: &[],
        };

        let draw_list = build_scene_with_options(
            &self.diagram,
            &self.controller.camera,
            self.controller.viewport,
            view,
            &options,
            &mut self.controller.cache,
        );

        self.ctx
            .set_transform(self.dpr, 0.0, 0.0, self.dpr, 0.0, 0.0)?;
        execute_draw_list_on_canvas2d(&self.ctx, &draw_list)
    }

    /// Handles a browser `pointerdown` event and re-renders. Returns the number
    /// of [`sqlly_diagram_scene::CanvasAction`]s produced.
    pub fn on_pointer_down(&mut self, ev: web_sys::PointerEvent) -> Result<usize, JsValue> {
        // Refresh cached origin on pointerdown (low frequency) so scrolled
        // pages stay aligned without reflowing on every pointermove/wheel.
        self.rect_dirty = true;
        let (left, top) = self.cached_origin();
        let dom_ev = DomEvent::PointerDown(DomPointerEvent::from_web_offset(&ev, left, top));
        let actions =
            dispatch_dom_event(&mut self.controller, &dom_ev, &self.diagram, &self.filters);
        let _ = self.render()?;
        Ok(actions.len())
    }

    /// Handles a browser `pointermove` event and re-renders only when dragging
    /// or when hover / actions changed.
    pub fn on_pointer_move(&mut self, ev: web_sys::PointerEvent) -> Result<usize, JsValue> {
        let (left, top) = self.cached_origin();
        let dom_ev = DomEvent::PointerMove(DomPointerEvent::from_web_offset(&ev, left, top));
        let idle = matches!(self.controller.drag, DragState::None);
        let prev_hover = self.controller.hover;
        let actions =
            dispatch_dom_event(&mut self.controller, &dom_ev, &self.diagram, &self.filters);
        if !idle || self.controller.hover != prev_hover || !actions.is_empty() {
            let _ = self.render()?;
        }
        Ok(actions.len())
    }

    /// Handles a browser `pointerup` event and re-renders.
    pub fn on_pointer_up(&mut self, ev: web_sys::PointerEvent) -> Result<usize, JsValue> {
        let (left, top) = self.cached_origin();
        let dom_ev = DomEvent::PointerUp(DomPointerEvent::from_web_offset(&ev, left, top));
        let actions =
            dispatch_dom_event(&mut self.controller, &dom_ev, &self.diagram, &self.filters);
        let _ = self.render()?;
        Ok(actions.len())
    }

    /// Handles a browser `pointercancel` event and re-renders.
    pub fn on_pointer_cancel(&mut self) -> Result<(), JsValue> {
        let _ = dispatch_dom_event(
            &mut self.controller,
            &DomEvent::PointerCancel,
            &self.diagram,
            &self.filters,
        );
        let _ = self.render()?;
        Ok(())
    }

    /// Handles a browser `wheel` event (pan or pointer-centric Ctrl/Meta zoom)
    /// and re-renders.
    pub fn on_wheel(&mut self, ev: web_sys::WheelEvent) -> Result<(), JsValue> {
        let (left, top) = self.cached_origin();
        let dom_ev = DomEvent::Wheel(DomWheelEvent::from_web_offset(&ev, left, top));
        let _ = dispatch_dom_event(&mut self.controller, &dom_ev, &self.diagram, &self.filters);
        let _ = self.render()?;
        Ok(())
    }

    /// Handles a browser `keydown` event and re-renders.
    pub fn on_key_down(&mut self, ev: web_sys::KeyboardEvent) -> Result<usize, JsValue> {
        let dom_ev = DomEvent::KeyDown(DomKeyEvent::from_web(&ev));
        let actions =
            dispatch_dom_event(&mut self.controller, &dom_ev, &self.diagram, &self.filters);
        let _ = self.render()?;
        Ok(actions.len())
    }

    /// Current camera zoom factor.
    #[must_use]
    pub fn zoom(&self) -> f64 {
        self.controller.camera.zoom
    }

    /// Current camera pan X in world logical pixels.
    #[must_use]
    pub fn pan_x(&self) -> f64 {
        self.controller.camera.pan.as_f64().0
    }

    /// Current camera pan Y in world logical pixels.
    #[must_use]
    pub fn pan_y(&self) -> f64 {
        self.controller.camera.pan.as_f64().1
    }

    /// Number of currently selected entities.
    #[must_use]
    pub fn selected_entity_count(&self) -> usize {
        self.controller.selection.len()
    }

    /// Number of currently selected notes.
    #[must_use]
    pub fn selected_note_count(&self) -> usize {
        self.controller.selected_notes.len()
    }

    /// Number of currently selected areas.
    #[must_use]
    pub fn selected_area_count(&self) -> usize {
        self.controller.selected_areas.len()
    }

    /// Configures a [`BrowserGrpcWebClient`] targeting `base_url` with an
    /// optional bearer token for unary gRPC-Web RPCs.
    pub fn configure_grpc_web(&mut self, base_url: String, bearer_token: Option<String>) {
        let mut client = BrowserGrpcWebClient::new(base_url);
        if let Some(token) = bearer_token {
            client = client.with_bearer_token(token);
        }
        self.grpc_client = Some(client);
    }

    /// Opens a realtime room over [`BrowserWsTransport`] and returns a JSON
    /// summary of the negotiated handshake (`revision`, `snapshot_required`).
    pub async fn connect_ws(
        &mut self,
        ws_url: String,
        diagram_id: String,
        last_revision: u64,
    ) -> Result<String, JsValue> {
        let uuid = Uuid::parse_str(&diagram_id)
            .map_err(|err| JsValue::from_str(&format!("invalid diagram_id UUID: {err}")))?;
        let transport = BrowserWsTransport::new();
        let request = OpenRoom {
            url: ws_url,
            request: wire::OpenRoomRequest {
                diagram_id: uuid.as_bytes().to_vec(),
                protocol_major: PROTOCOL_MAJOR,
                protocol_minor: PROTOCOL_MINOR,
                last_revision,
                capability_mask: DiagramSession::requested_capabilities(),
            },
        };
        let info = transport
            .connect(request)
            .await
            .map_err(|err| JsValue::from_str(&err.to_string()))?;
        let summary = serde_json::json!({
            "revision": info.response.revision,
            "snapshot_required": info.response.snapshot_required,
            "has_snapshot": info.snapshot.is_some(),
        })
        .to_string();
        self.ws_transport = Some(transport);
        Ok(summary)
    }

    /// Invokes unary `DiagramService/OpenRoom` through the configured
    /// [`BrowserGrpcWebClient`] and returns a JSON summary.
    pub async fn fetch_grpc_open_room(
        &self,
        diagram_id: String,
        last_revision: u64,
    ) -> Result<String, JsValue> {
        let client = self
            .grpc_client
            .as_ref()
            .ok_or_else(|| JsValue::from_str("gRPC-Web client not configured"))?;
        let uuid = Uuid::parse_str(&diagram_id)
            .map_err(|err| JsValue::from_str(&format!("invalid diagram_id UUID: {err}")))?;
        let req = wire::OpenRoomRequest {
            diagram_id: uuid.as_bytes().to_vec(),
            protocol_major: PROTOCOL_MAJOR,
            protocol_minor: PROTOCOL_MINOR,
            last_revision,
            capability_mask: DiagramSession::requested_capabilities(),
        };
        let (resp, status) = client
            .open_room(&req)
            .await
            .map_err(|err| JsValue::from_str(&err.to_string()))?;
        Ok(serde_json::json!({
            "grpc_status": status.code,
            "revision": resp.revision,
            "snapshot_required": resp.snapshot_required,
        })
        .to_string())
    }

    /// Closes the active [`BrowserWsTransport`], if any.
    pub async fn disconnect_ws(&mut self) -> Result<(), JsValue> {
        if let Some(transport) = self.ws_transport.take() {
            transport
                .close()
                .await
                .map_err(|err| JsValue::from_str(&err.to_string()))?;
        }
        Ok(())
    }
}

fn logical_size(w: f64, h: f64) -> Size {
    Size::new(
        Fixed::from_f64(w).unwrap_or(Fixed::ZERO),
        Fixed::from_f64(h).unwrap_or(Fixed::ZERO),
    )
}

fn px(v: f64) -> LogicalPx {
    LogicalPx::from_f64(v).unwrap_or(LogicalPx(0))
}

fn demo_diagram() -> Diagram {
    let diagram_id = DiagramId::new(Uuid::from_u128(1));
    let schema_id = SchemaId::new(Uuid::from_u128(2));
    let users_id = EntityId::new(Uuid::from_u128(3));
    let orders_id = EntityId::new(Uuid::from_u128(4));
    let users_col = ColumnId::new(Uuid::from_u128(5));
    let orders_col = ColumnId::new(Uuid::from_u128(6));
    let orders_user = ColumnId::new(Uuid::from_u128(7));
    let rel_id = RelationshipId::new(Uuid::from_u128(8));
    let users_pk = ConstraintId::new(Uuid::from_u128(9));
    let orders_pk = ConstraintId::new(Uuid::from_u128(10));

    let col = |id: ColumnId, name: &str| Column {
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

    let mut diagram = Diagram::new(diagram_id, "browser-smoke-demo", Dialect::Postgres);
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
            columns: vec![users_col],
            column_data: BTreeMap::from([(users_col, col(users_col, "id"))]),
            constraints: BTreeMap::from([(
                users_pk,
                Constraint {
                    id: users_pk,
                    kind: ConstraintKind::PrimaryKey,
                    columns: vec![users_col],
                    name: Some("users_pkey".into()),
                    expression: None,
                    enforcement: Default::default(),
                },
            )]),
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
            columns: vec![orders_col, orders_user],
            column_data: BTreeMap::from([
                (orders_col, col(orders_col, "id")),
                (orders_user, col(orders_user, "user_id")),
            ]),
            constraints: BTreeMap::from([(
                orders_pk,
                Constraint {
                    id: orders_pk,
                    kind: ConstraintKind::PrimaryKey,
                    columns: vec![orders_col],
                    name: Some("orders_pkey".into()),
                    expression: None,
                    enforcement: Default::default(),
                },
            )]),
            indexes: BTreeMap::new(),
            comment: None,
            definition: None,
            source_identity: None,
        },
    );
    diagram.relationships.insert(
        rel_id,
        Relationship {
            id: rel_id,
            source_entity: orders_id,
            target_entity: users_id,
            column_pairs: vec![(orders_user, users_col)],
            kind: RelationshipKind::ForeignKey,
            cardinality: Cardinality::OneToMany,
            on_delete: None,
            on_update: None,
            provenance: Provenance::UserCreated,
            constraint_name: Some("orders_user_fkey".into()),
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
                    h: px(72.0),
                },
            ),
            (
                orders_id,
                ModelSize {
                    w: px(180.0),
                    h: px(92.0),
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
