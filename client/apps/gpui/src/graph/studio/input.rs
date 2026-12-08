//! Canvas pointer and keyboard handling, and the right-click menus.
//!
//! Presses start on the canvas element; moves and the release are read by
//! window-level listeners the canvas registers while painting, so a drag
//! that leaves the canvas (or the window) still ends cleanly (G30).

use gpui::Focusable as _;
use gpui::{
    ClickEvent, Context, DismissEvent, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, PinchEvent, Pixels, Point, ScrollEvent, Window, px,
};
use gpui_component::menu::{PopupMenu, PopupMenuItem};
use sqlly_intel::graph::studio::ir::Direction;
use sqlly_intel::graph::studio::schema::TypeId;

use super::model::{
    DRAG_THRESHOLD_PX, EdgeGeom, Heading, HitNode, LabelBox, NODE_RADIUS, ZOOM_STEP, edge_geometry,
    edge_label_font, hit_edge, hit_label, hit_node, nearest_in_heading, nodes_in_band,
    reading_order, step_in_order,
};
use super::view::{CanvasDrag, DoubleClick, Inspected, Panel, PanelDrag, StudioView};
use crate::app::StatusLevel;
use crate::localization;
use crate::theme::Theme;

/// What a context-menu item does to the view.
type MenuAction = Box<dyn Fn(&mut StudioView, &mut Context<StudioView>)>;

impl StudioView {
    // ---- what is drawn -------------------------------------------------------

    /// Visible nodes that pass the type filters, in draw order.
    pub(super) fn drawn_nodes(&self) -> Vec<(String, (f32, f32))> {
        self.scene
            .visible_nodes()
            .filter(|n| !self.hidden_types.contains(&n.type_id))
            .filter(|n| self.perspective.allows_node(&n.type_id))
            .filter_map(|n| {
                let id = n.id.canonical();
                let p = self.positions.get(&id).copied()?;
                Some((id, p))
            })
            .collect()
    }

    /// Visible edges between drawn nodes, with their world geometry.
    pub(super) fn drawn_edges(&self) -> Vec<(String, EdgeGeom)> {
        let nodes: std::collections::BTreeMap<String, (f32, f32)> =
            self.drawn_nodes().into_iter().collect();
        self.scene
            .visible_edges()
            .filter(|e| !self.hidden_edge_types.contains(&e.type_id))
            .filter(|e| self.perspective.allows_edge(&e.type_id))
            .filter_map(|e| {
                let s = e.id.source().canonical();
                let t = e.id.target().canonical();
                let a = *nodes.get(&s)?;
                let b = *nodes.get(&t)?;
                let id = e.id.canonical();
                let parallel = self.scene.parallel_index(&id);
                Some((
                    id,
                    edge_geometry(a, b, parallel, s > t, (NODE_RADIUS, NODE_RADIUS)),
                ))
            })
            .collect()
    }

    pub(super) fn canvas_local(&self, position: Point<Pixels>) -> Option<(f32, f32)> {
        let b = self.canvas_bounds.get()?;
        Some((
            f32::from(position.x - b.origin.x),
            f32::from(position.y - b.origin.y),
        ))
    }

    fn node_under(&self, local: (f32, f32)) -> Option<String> {
        let nodes = self.drawn_nodes();
        let hits: Vec<HitNode> = nodes
            .iter()
            .map(|(_, p)| HitNode {
                position: *p,
                radius: NODE_RADIUS,
            })
            .collect();
        hit_node(&hits, &self.camera, local).map(|i| nodes[i].0.clone())
    }

    fn edge_under(&self, local: (f32, f32)) -> Option<String> {
        let edges = self.drawn_edges();
        let geoms: Vec<EdgeGeom> = edges.iter().map(|(_, g)| *g).collect();
        if let Some(i) = hit_edge(&geoms, &self.camera, local) {
            return Some(edges[i].0.clone());
        }
        // A label sits across its edge's midpoint and is wider than the
        // line's hit tolerance: clicking its text picks the edge too.
        let font = edge_label_font(Theme::font_size(), self.camera.zoom);
        let (ids, boxes): (Vec<&String>, Vec<LabelBox>) = edges
            .iter()
            .filter_map(|(id, geom)| {
                let edge = self.scene.edge(id)?;
                let label =
                    self.edge_label(edge, self.selected_edges.contains(id), self.camera.zoom)?;
                let mid = self.camera.to_screen(geom.midpoint());
                Some((id, LabelBox::new(mid, &label, font)))
            })
            .unzip();
        hit_label(&boxes, local).map(|i| ids[i].clone())
    }

    // ---- pointer -------------------------------------------------------------

    pub(super) fn on_canvas_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.close_menu(cx);
        self.suggestions_open = false;
        // Hover is not tracked while a press drags, so a tooltip from
        // before the press would stay behind where the drag started.
        self.hovered = None;
        let Some(local) = self.canvas_local(event.position) else {
            return;
        };
        let additive = event.modifiers.shift;
        if let Some(id) = self.node_under(local) {
            if event.click_count >= 2 {
                self.drag = CanvasDrag::None;
                self.select_only(Some(id.clone()));
                match self.double_click {
                    DoubleClick::Expand => self.expand(vec![id], Direction::Both, Vec::new(), cx),
                    DoubleClick::Inspect => self.inspect(Inspected::Node(id)),
                }
                cx.notify();
                return;
            }
            if additive {
                if !self.scene.selection.remove(&id) {
                    self.scene.selection.insert(id.clone());
                }
            } else if !self.scene.selection.contains(&id) {
                self.select_only(Some(id.clone()));
            }
            self.inspected = Some(Inspected::Node(id.clone()));
            self.focus_node = Some(id.clone());
            let ids = if self.scene.selection.contains(&id) {
                self.selected_nodes()
            } else {
                vec![id]
            };
            let origin = ids
                .iter()
                .map(|k| self.positions.get(k).copied().unwrap_or_default())
                .collect();
            self.drag = CanvasDrag::Nodes {
                start: local,
                ids,
                origin,
                moved: false,
            };
        } else if let Some(edge) = self.edge_under(local) {
            if !additive {
                self.scene.selection.clear();
                self.selected_edges.clear();
            }
            self.selected_edges.insert(edge.clone());
            self.inspected = Some(Inspected::Edge(edge));
            self.drag = CanvasDrag::None;
        } else if additive {
            self.drag = CanvasDrag::Band {
                start: local,
                current: local,
                additive: true,
            };
        } else {
            self.drag = CanvasDrag::Pan {
                start: local,
                pan0: self.camera.pan,
                moved: false,
            };
        }
        cx.notify();
    }

    pub(super) fn on_canvas_right_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        let Some(local) = self.canvas_local(event.position) else {
            return;
        };
        if let Some(id) = self.node_under(local) {
            if !self.scene.selection.contains(&id) {
                // With one node selected, right-clicking another keeps it:
                // the menu's "Find path to selected node" needs that pair.
                if self.selected_nodes().len() == 1 {
                    self.scene.selection.insert(id.clone());
                    self.selected_edges.clear();
                    self.inspected = Some(Inspected::Node(id.clone()));
                    self.focus_node = Some(id.clone());
                } else {
                    self.select_only(Some(id.clone()));
                }
            }
            self.open_node_menu(id, event.position, window, cx);
        } else if let Some(edge) = self.edge_under(local) {
            self.selected_edges.insert(edge.clone());
            self.inspected = Some(Inspected::Edge(edge.clone()));
            self.open_edge_menu(edge, event.position, window, cx);
        } else {
            self.open_canvas_menu(event.position, window, cx);
        }
        cx.notify();
    }

    /// Hover (no button): tooltips for truncated captions and edge types.
    pub(super) fn on_canvas_hover(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.drag != CanvasDrag::None || event.pressed_button.is_some() {
            return;
        }
        let Some(local) = self.canvas_local(event.position) else {
            return;
        };
        let hovered = self
            .node_under(local)
            .map(Inspected::Node)
            .or_else(|| self.edge_under(local).map(Inspected::Edge))
            .map(|h| (h, local));
        let changed = match (&self.hovered, &hovered) {
            (Some((a, _)), Some((b, _))) => a != b,
            (None, None) => false,
            _ => true,
        };
        self.hovered = hovered;
        if changed {
            cx.notify();
        }
    }

    /// Window-level move while a canvas press is active.
    pub(super) fn on_drag_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        let Some(local) = self.canvas_local(event.position) else {
            return;
        };
        match &mut self.drag {
            CanvasDrag::None => return,
            CanvasDrag::Pan { start, pan0, moved } => {
                let d = (local.0 - start.0, local.1 - start.1);
                if !*moved && d.0.hypot(d.1) < DRAG_THRESHOLD_PX {
                    return;
                }
                *moved = true;
                self.camera.pan = (pan0.0 + d.0, pan0.1 + d.1);
            }
            CanvasDrag::Nodes {
                start,
                ids,
                origin,
                moved,
            } => {
                let d = (local.0 - start.0, local.1 - start.1);
                if !*moved && d.0.hypot(d.1) < DRAG_THRESHOLD_PX {
                    return;
                }
                *moved = true;
                let z = self.camera.zoom.max(0.01);
                let moves: Vec<(String, (f32, f32))> = ids
                    .iter()
                    .zip(origin.iter())
                    .map(|(k, o)| (k.clone(), (o.0 + d.0 / z, o.1 + d.1 / z)))
                    .collect();
                for (k, p) in moves {
                    self.positions.insert(k, p);
                }
            }
            CanvasDrag::Band { current, .. } => *current = local,
        }
        cx.notify();
    }

    /// Window-level release: ends whatever the press started, wherever the
    /// pointer is now.
    pub(super) fn on_drag_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        let drag = std::mem::replace(&mut self.drag, CanvasDrag::None);
        match drag {
            CanvasDrag::None => return,
            CanvasDrag::Pan { moved: false, .. } => {
                // A click on empty canvas clears the selection.
                self.scene.selection.clear();
                self.selected_edges.clear();
                self.highlight = None;
            }
            CanvasDrag::Pan { .. } => {}
            CanvasDrag::Nodes {
                ids,
                origin,
                moved: true,
                ..
            } => {
                // Dropping pins (spec §4). One undo step restores both the
                // old positions and the unpinned state.
                let before: Vec<(String, (f32, f32))> = ids.iter().cloned().zip(origin).collect();
                self.scene.set_positions(&before, false);
                self.scene.set_pinned(&ids, true);
                let after: Vec<(String, (f32, f32))> = ids
                    .iter()
                    .filter_map(|k| self.positions.get(k).map(|p| (k.clone(), *p)))
                    .collect();
                self.scene.set_positions(&after, false);
            }
            CanvasDrag::Nodes { .. } => {}
            CanvasDrag::Band {
                start,
                current,
                additive,
            } => {
                let nodes = self.drawn_nodes();
                let hits: Vec<HitNode> = nodes
                    .iter()
                    .map(|(_, p)| HitNode {
                        position: *p,
                        radius: NODE_RADIUS,
                    })
                    .collect();
                if !additive {
                    self.scene.selection.clear();
                }
                for i in nodes_in_band(&hits, &self.camera, start, current) {
                    self.scene.selection.insert(nodes[i].0.clone());
                }
            }
        }
        cx.notify();
    }

    pub(super) fn on_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta = event.delta.pixel_delta(px(24.0));
        let (dx, dy) = (f32::from(delta.x), f32::from(delta.y));
        if event.modifiers.secondary(cx) || event.modifiers.control {
            if let Some(anchor) = self.canvas_local(event.position) {
                let z = self.camera.zoom * (1.0 + dy / 240.0);
                self.camera.zoom_about(z, anchor);
            }
        } else {
            self.camera.pan = (self.camera.pan.0 + dx, self.camera.pan.1 + dy);
        }
        cx.stop_propagation();
        cx.notify();
    }

    pub(super) fn on_pinch(
        &mut self,
        event: &PinchEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(anchor) = self.canvas_local(event.position) {
            let z = self.camera.zoom * (1.0 + event.delta);
            self.camera.zoom_about(z, anchor);
        }
        cx.stop_propagation();
        cx.notify();
    }

    fn zoom_step(&mut self, factor: f32) {
        let (w, h) = self.view_size();
        let z = self.camera.zoom * factor;
        self.camera.zoom_about(z, (w / 2.0, h / 2.0));
    }

    // ---- panel dividers ------------------------------------------------------

    pub(super) fn start_panel_drag(&mut self, panel: Panel, at: f32) {
        let size0 = match panel {
            Panel::Left => self.left_w,
            Panel::Right => self.right_w,
            Panel::Bottom => self.bottom_h,
        };
        self.panel_drag = Some(PanelDrag {
            panel,
            start: at,
            size0,
        });
    }

    pub(super) fn on_root_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.panel_drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.panel_drag = None;
            return;
        }
        let (x, y) = (f32::from(event.position.x), f32::from(event.position.y));
        match drag.panel {
            Panel::Left => self.left_w = (drag.size0 + x - drag.start).clamp(160.0, 520.0),
            Panel::Right => self.right_w = (drag.size0 - (x - drag.start)).clamp(200.0, 620.0),
            Panel::Bottom => self.bottom_h = (drag.size0 - (y - drag.start)).clamp(100.0, 640.0),
        }
        cx.notify();
    }

    pub(super) fn on_root_mouse_up(
        &mut self,
        _event: &MouseUpEvent,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) {
        self.panel_drag = None;
    }

    // ---- keyboard ------------------------------------------------------------

    pub(super) fn inspect(&mut self, what: Inspected) {
        self.inspected = Some(what);
        self.right_collapsed = false;
    }

    pub(super) fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = event.keystroke.key.as_str();
        let m = event.keystroke.modifiers;
        let typing = self.search_input.focus_handle(cx).is_focused(window);
        if m.secondary(cx) {
            let handled = match key {
                "f" => {
                    self.search_input.update(cx, |s, cx| s.focus(window, cx));
                    true
                }
                "z" if m.shift => {
                    self.redo(cx);
                    true
                }
                "z" => {
                    self.undo(cx);
                    true
                }
                "=" | "+" => {
                    self.zoom_step(ZOOM_STEP);
                    true
                }
                "-" => {
                    self.zoom_step(1.0 / ZOOM_STEP);
                    true
                }
                "0" => {
                    let (w, h) = self.view_size();
                    self.camera.zoom_about(1.0, (w / 2.0, h / 2.0));
                    true
                }
                "a" if !typing => {
                    let ids: Vec<String> = self.drawn_nodes().into_iter().map(|(k, _)| k).collect();
                    self.scene.selection = ids.into_iter().collect();
                    true
                }
                _ => false,
            };
            if handled {
                cx.stop_propagation();
                cx.notify();
            }
            return;
        }
        if key == "escape" {
            if self.menu.is_some() {
                self.close_menu(cx);
            } else if self.suggestions_open {
                self.suggestions_open = false;
            } else if self.cancel_all(cx) {
            } else if typing {
                window.focus(&self.focus_handle, cx);
            } else {
                self.scene.selection.clear();
                self.selected_edges.clear();
                self.highlight = None;
            }
            cx.stop_propagation();
            cx.notify();
            return;
        }
        if typing {
            return;
        }
        let handled = match key {
            "tab" => {
                let order = reading_order(&self.drawn_nodes());
                let next = step_in_order(&order, self.focus_node.as_deref(), !m.shift);
                self.focus_to(next);
                true
            }
            "left" | "right" | "up" | "down" => {
                let heading = match key {
                    "left" => Heading::Left,
                    "right" => Heading::Right,
                    "up" => Heading::Up,
                    _ => Heading::Down,
                };
                let nodes = self.drawn_nodes();
                let next = match &self.focus_node {
                    Some(cur) => nearest_in_heading(&nodes, cur, heading),
                    None => step_in_order(&reading_order(&nodes), None, true),
                };
                if next.is_some() {
                    self.focus_to(next);
                }
                true
            }
            "enter" => {
                if let Some(id) = self.focus_node.clone() {
                    self.expand(vec![id], Direction::Both, Vec::new(), cx);
                }
                true
            }
            "space" => {
                if let Some(id) = self.focus_node.clone() {
                    self.select_only(Some(id.clone()));
                    self.inspect(Inspected::Node(id));
                }
                true
            }
            "delete" | "backspace" => {
                let mut ids = self.selected_nodes();
                if ids.is_empty()
                    && let Some(f) = self.focus_node.clone()
                {
                    ids.push(f);
                }
                self.remove_nodes(ids, cx);
                true
            }
            _ => false,
        };
        if handled {
            cx.stop_propagation();
            cx.notify();
        }
    }

    /// Move the keyboard cursor, selecting the node and keeping it in view.
    fn focus_to(&mut self, id: Option<String>) {
        let Some(id) = id else {
            return;
        };
        self.select_only(Some(id.clone()));
        if let Some(p) = self.positions.get(&id).copied() {
            let s = self.camera.to_screen(p);
            let (w, h) = self.view_size();
            if s.0 < 0.0 || s.1 < 0.0 || s.0 > w || s.1 > h {
                self.camera.pan = (
                    self.camera.pan.0 + w / 2.0 - s.0,
                    self.camera.pan.1 + h / 2.0 - s.1,
                );
            }
        }
    }

    /// Up/Down/Tab/Escape over the search suggestions; captured before the
    /// input sees them.
    pub(super) fn on_search_key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.suggestions_open || self.suggestions.is_empty() {
            return;
        }
        let n = self.suggestions.len();
        match event.keystroke.key.as_str() {
            "down" => self.suggestion_ix = (self.suggestion_ix + 1) % n,
            "up" => self.suggestion_ix = (self.suggestion_ix + n - 1) % n,
            "tab" => self.accept_suggestion(window, cx),
            "escape" => self.suggestions_open = false,
            _ => return,
        }
        cx.stop_propagation();
        cx.notify();
    }

    // ---- context menus -------------------------------------------------------

    pub(super) fn close_menu(&mut self, cx: &mut Context<Self>) {
        if self.menu.take().is_some() {
            self.menu_dismiss = None;
            cx.notify();
        }
    }

    fn show_menu(
        &mut self,
        menu: gpui::Entity<PopupMenu>,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let dismiss = cx.subscribe(&menu, |this, _menu, _: &DismissEvent, cx| {
            this.close_menu(cx)
        });
        crate::tooltip::menu_opened(cx);
        self.menu = Some((menu, position));
        self.menu_dismiss = Some(dismiss);
    }

    fn open_node_menu(
        &mut self,
        id: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(cx);
        let this = cx.entity();
        let Some(node) = self.scene.node(&id) else {
            return;
        };
        let pinned = node.pinned;
        let identity = node.id.display();
        let last_expansion = node.provenance.iter().next_back().copied();
        let edge_types: Vec<(TypeId, String)> = self
            .schema
            .edge_types_touching(&node.type_id)
            .into_iter()
            .map(|e| (e.id.clone(), e.name.clone()))
            .collect();
        let other_selected = self.selected_nodes().into_iter().find(|k| k != &id);
        let selection = {
            let s = self.selected_nodes();
            if s.contains(&id) { s } else { vec![id.clone()] }
        };
        let menu = PopupMenu::build(window, cx, move |menu, window, cx| {
            let act = |label: String, f: MenuAction| {
                let this = this.clone();
                PopupMenuItem::new(label).on_click(move |_: &ClickEvent, _w, app| {
                    this.update(app, |v, cx| {
                        v.close_menu(cx);
                        f(v, cx);
                        cx.notify();
                    });
                })
            };
            let sel = selection.clone();
            let id1 = id.clone();
            let mut menu = menu
                .item(act(
                    localization::text("graph.studio.menu.expand_all"),
                    Box::new(move |v, cx| v.expand(sel.clone(), Direction::Both, Vec::new(), cx)),
                ))
                .item({
                    let sel = selection.clone();
                    act(
                        localization::text("graph.studio.menu.expand_out"),
                        Box::new(move |v, cx| {
                            v.expand(sel.clone(), Direction::Outgoing, Vec::new(), cx)
                        }),
                    )
                })
                .item({
                    let sel = selection.clone();
                    act(
                        localization::text("graph.studio.menu.expand_in"),
                        Box::new(move |v, cx| {
                            v.expand(sel.clone(), Direction::Incoming, Vec::new(), cx)
                        }),
                    )
                });
            if !edge_types.is_empty() {
                let types = edge_types.clone();
                let sel = selection.clone();
                let this2 = this.clone();
                menu = menu.submenu(
                    localization::text("graph.studio.menu.expand_by_type"),
                    window,
                    cx,
                    move |mut sub, _w, _cx| {
                        for (type_id, name) in &types {
                            let this = this2.clone();
                            let sel = sel.clone();
                            let type_id = type_id.clone();
                            sub = sub.item(PopupMenuItem::new(name.clone()).on_click(
                                move |_: &ClickEvent, _w, app| {
                                    this.update(app, |v, cx| {
                                        v.close_menu(cx);
                                        v.expand(
                                            sel.clone(),
                                            Direction::Both,
                                            vec![type_id.clone()],
                                            cx,
                                        );
                                    });
                                },
                            ));
                        }
                        sub
                    },
                );
            }
            menu = menu
                .item({
                    let id = id1.clone();
                    act(
                        localization::text("graph.studio.menu.count_neighbours"),
                        Box::new(move |v, cx| {
                            v.inspect(Inspected::Node(id.clone()));
                            v.count_neighbours(id.clone(), cx);
                        }),
                    )
                })
                .separator();
            {
                let id = id1.clone();
                let other = other_selected.clone();
                let mut item = act(
                    localization::text("graph.studio.menu.find_path"),
                    Box::new(move |v, cx| {
                        if let Some(o) = other.clone() {
                            v.find_path(o, id.clone(), cx);
                        }
                    }),
                );
                if other_selected.is_none() {
                    item = item.disabled(true);
                }
                menu = menu.item(item);
            }
            menu = menu
                .item({
                    let id = id1.clone();
                    act(
                        localization::text("graph.studio.menu.inspect"),
                        Box::new(move |v, _cx| v.inspect(Inspected::Node(id.clone()))),
                    )
                })
                .item({
                    let id = id1.clone();
                    act(
                        localization::text("graph.studio.menu.open_row"),
                        Box::new(move |v, cx| v.open_row_in_tab(id.clone(), cx)),
                    )
                })
                .item({
                    let identity = identity.clone();
                    act(
                        localization::text("graph.studio.menu.copy_identity"),
                        Box::new(move |v, cx| v.copy_text(identity.clone(), cx)),
                    )
                })
                .separator()
                .item({
                    let sel = selection.clone();
                    let label = if pinned {
                        localization::text("graph.studio.menu.unpin")
                    } else {
                        localization::text("graph.studio.menu.pin")
                    };
                    act(
                        label,
                        Box::new(move |v, cx| v.set_pinned(sel.clone(), !pinned, cx)),
                    )
                })
                .item({
                    let sel = selection.clone();
                    act(
                        localization::text("graph.studio.menu.hide"),
                        Box::new(move |v, cx| v.set_hidden(sel.clone(), true, cx)),
                    )
                });
            if let Some(exp) = last_expansion {
                menu = menu.item(act(
                    localization::text("graph.studio.menu.collapse"),
                    Box::new(move |v, cx| v.collapse(exp, cx)),
                ));
            }
            let sel = selection.clone();
            menu.item(act(
                localization::text("graph.studio.menu.remove"),
                Box::new(move |v, cx| v.remove_nodes(sel.clone(), cx)),
            ))
        });
        self.show_menu(menu, position, cx);
    }

    fn open_edge_menu(
        &mut self,
        id: String,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(cx);
        let this = cx.entity();
        let Some(edge) = self.scene.edge(&id) else {
            return;
        };
        let identity = edge.id.canonical();
        let type_id = edge.type_id.clone();
        let ends = vec![edge.id.source().canonical(), edge.id.target().canonical()];
        let menu = PopupMenu::build(window, cx, move |menu, _window, _cx| {
            let act = |label: String, f: MenuAction| {
                let this = this.clone();
                PopupMenuItem::new(label).on_click(move |_: &ClickEvent, _w, app| {
                    this.update(app, |v, cx| {
                        v.close_menu(cx);
                        f(v, cx);
                        cx.notify();
                    });
                })
            };
            let id1 = id.clone();
            let ends1 = ends.clone();
            let t1 = type_id.clone();
            let id2 = id.clone();
            let identity = identity.clone();
            menu.item(act(
                localization::text("graph.studio.menu.edge_inspect"),
                Box::new(move |v, _cx| v.inspect(Inspected::Edge(id1.clone()))),
            ))
            .item(act(
                localization::text("graph.studio.menu.select_endpoints"),
                Box::new(move |v, _cx| {
                    v.scene.selection = ends1.iter().cloned().collect();
                }),
            ))
            .item(act(
                localization::text("graph.studio.menu.isolate_type"),
                Box::new(move |v, cx| v.isolate_edge_type(t1.clone(), cx)),
            ))
            .item(act(
                localization::text("graph.studio.menu.edge_hide"),
                Box::new(move |v, cx| v.set_hidden(vec![id2.clone()], true, cx)),
            ))
            .item(act(
                localization::text("graph.studio.menu.edge_copy_identity"),
                Box::new(move |v, cx| v.copy_text(identity.clone(), cx)),
            ))
        });
        self.show_menu(menu, position, cx);
    }

    fn open_canvas_menu(
        &mut self,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.close_menu(cx);
        let this = cx.entity();
        let empty = self.scene.is_empty();
        let menu = PopupMenu::build(window, cx, move |menu, _window, _cx| {
            let act = |label: String, f: MenuAction| {
                let this = this.clone();
                PopupMenuItem::new(label).on_click(move |_: &ClickEvent, _w, app| {
                    this.update(app, |v, cx| {
                        v.close_menu(cx);
                        f(v, cx);
                        cx.notify();
                    });
                })
            };
            menu.item(
                act(
                    localization::text("graph.studio.menu.fit_all"),
                    Box::new(|v, _cx| v.fit_all()),
                )
                .disabled(empty),
            )
            .item(
                act(
                    localization::text("graph.studio.menu.relayout"),
                    Box::new(|v, cx| v.relayout(true, cx)),
                )
                .disabled(empty),
            )
            .item(act(
                localization::text("graph.studio.menu.show_all"),
                Box::new(|v, cx| v.show_everything(cx)),
            ))
            .separator()
            .item(
                act(
                    localization::text("graph.studio.menu.clear"),
                    Box::new(|v, cx| {
                        v.clear_scene(cx);
                        v.set_notice(
                            StatusLevel::Info,
                            localization::text("graph.studio.notice.cleared"),
                        );
                    }),
                )
                .disabled(empty),
            )
        });
        self.show_menu(menu, position, cx);
    }
}
