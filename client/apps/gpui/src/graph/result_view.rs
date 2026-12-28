//! Graph result view (features 10–14): a force-directed node-link view of
//! the active result set, docked beside the results grid.
//!
//! Opened from the results toolbar's Graph control or Tools → Show as Graph
//! in the grid's context menu. The result becomes a graph through
//! `infer_bindings` + `extract_graph` (with the query's own pattern, and the
//! graph's definition when the connection's catalog has one); everything
//! that is not drawing — layout, styling, paths, selection mapping, expand
//! requests — lives in `sqlly_intel::graph::view` and is unit-tested there.
//!
//! Interaction: drag empty space to pan, scroll or pinch to zoom, drag a
//! node to move and pin it, click a node or edge to select it (and its grid
//! row), double-click a node to load its neighbours (feature 11).

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Bounds, ContentMask, Context, Corners, Edges, Entity, FontWeight, Hsla,
    MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Render,
    ScrollEvent, SharedString, Subscription, TextAlign, TextRun, TransformationMatrix, WeakEntity,
    Window, canvas, div, point, prelude::*, px, size,
};
use gpui_component::Selectable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{DropdownMenu, PopupMenuItem};
use sqlly_core::{CellValue, ConnectionProfile, ResultColumn};
use sqlly_intel::graph::view::expand::needs_catalog;
use sqlly_intel::graph::view::path::{all_chains, chains_for_row};
use sqlly_intel::graph::view::selection::neighborhood;
use sqlly_intel::graph::view::style::{
    NodeIcon, PALETTE_LEN, SIZE_BY_DEGREE, legend, numeric_properties, property_names,
    resolve_visuals,
};
use sqlly_intel::graph::view::viewport::{curve_point, curve_tangent, edge_bends, edge_curve};
use sqlly_intel::graph::view::{
    ExpandBlocker, ForceLayout, GraphElement, LayoutParams, LinkedSelection, NodeVisual, PathChain,
    QueryGraphContext, StyleRules, Vec2, Viewport, context_for_query, expand_request_for_node,
    merge_expansion,
};
use sqlly_intel::graph::{ExpandDirection, GraphResult, extract_graph, infer_bindings};
use sqlly_lang::graph::PropertyGraph;
use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_services::Services;

use super::layout::{MAX_NODES, step_frame, warmup_ticks};
use super::linked_selection::{select_grid_row, selected_result_rows};
use super::masked::{GraphMasks, GraphNames, without_hidden};
use super::style::{icon_asset, icon_label, load_rules, on_slot_color, save_rules, slot_color};
use crate::localization::{format as tr_format, text as tr};
use crate::results::ResultsView;
use crate::theme::Theme;

/// Rows read into the graph; a larger result is graphed from its first rows.
pub const MAX_ROWS: usize = 20_000;
const LIMIT_CHOICES: [u32; 4] = [10, 25, 50, 100];
const LAYOUT_SEED: u64 = 0x5eed_6a7a;

/// Layout seed: `SQLLY_GRAPH_LAYOUT_SEED` when set (demo recordings pin it so
/// every take places nodes the same way), else a fixed default. The layout is
/// deterministic either way.
fn layout_seed() -> u64 {
    std::env::var("SQLLY_GRAPH_LAYOUT_SEED")
        .ok()
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(LAYOUT_SEED)
}

/// The graph view docked beside the grid, owned by [`ResultsView`].
pub struct GraphPanel {
    pub view: Entity<GraphResultView>,
}

/// What the view is built from: one result set and where it came from.
#[derive(Clone)]
pub struct GraphSource {
    pub slot: usize,
    pub columns: Vec<ResultColumn>,
    pub rows: Arc<Vec<Vec<CellValue>>>,
    pub sql: String,
    pub db: DatabaseType,
    pub profile: Option<ConnectionProfile>,
    pub services: Option<Services>,
    signature: u64,
    masks: GraphMasks,
}

impl GraphSource {
    /// Cheap identity of the source: re-running the query or switching
    /// result tabs changes it.
    pub fn signature(&self) -> u64 {
        self.signature
    }
}

/// Rows past the first `MAX_ROWS + 1` are never read into the graph, so they
/// are left out: the panel hashes the full result and the [`GraphSource`] its
/// capped copy, and both must agree or every render reloads the graph.
fn signature(slot: usize, columns: &[ResultColumn], rows: &[Vec<CellValue>], sql: &str) -> u64 {
    let rows = &rows[..rows.len().min(MAX_ROWS + 1)];
    let mut h = std::collections::hash_map::DefaultHasher::new();
    slot.hash(&mut h);
    sql.hash(&mut h);
    rows.len().hash(&mut h);
    for c in columns {
        c.name.hash(&mut h);
    }
    for row in [rows.first(), rows.last()].into_iter().flatten() {
        format!("{row:?}").hash(&mut h);
    }
    h.finish()
}

/// Whether a result reads as a graph (decides if the toolbar shows Graph).
pub fn looks_like_graph(
    columns: &[ResultColumn],
    first_row: Option<&[CellValue]>,
    sql: &str,
    db: DatabaseType,
) -> bool {
    let ctx = context_for_query(db, sql);
    let b = infer_bindings(columns, first_row, ctx.pattern.as_ref(), None);
    if !b.is_empty() {
        return true;
    }
    // SQL Server MATCH results repeat column names (`p1.name, p2.name`) and
    // fold SHORTEST_PATH into `STRING_AGG … WITHIN GROUP (GRAPH PATH)`, so
    // the names say nothing; the query's own reader (`engine_graph`) maps
    // them through the MATCH. A select over a MATCH is enough to offer it.
    db == DatabaseType::SqlServer
        && !columns.is_empty()
        && sqlly_intel::graph::engines::sqlserver::statement::query_blocks(sql)
            .iter()
            .any(|b| !b.matches.is_empty() && !b.select.is_empty())
}

enum ModelState {
    /// The target expands by element id (AGE, FalkorDB) or has no catalog.
    NotNeeded,
    Loading,
    Ready(Option<PropertyGraph>),
    Failed(String),
}

enum Drag {
    Pan {
        last: Point<Pixels>,
        moved: bool,
    },
    Node {
        id: String,
        last: Point<Pixels>,
        moved: bool,
    },
}

struct Status {
    text: String,
    error: bool,
}

pub struct GraphResultView {
    results: WeakEntity<ResultsView>,
    source: GraphSource,
    source_signature: u64,
    ctx: QueryGraphContext,
    model: ModelState,
    graph: GraphResult,
    dropped_nodes: usize,
    layout: ForceLayout,
    viewport: Viewport,
    auto_fit: bool,
    rules: StyleRules,
    visuals: Vec<NodeVisual>,
    node_slot: HashMap<String, usize>,
    selection: LinkedSelection,
    hover: Option<GraphElement>,
    drag: Option<Drag>,
    canvas_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    status: Option<Status>,
    direction: ExpandDirection,
    limit: u32,
    next_row: usize,
    expanding: HashSet<String>,
    show_path: bool,
    path_index: usize,
    show_style: bool,
    last_grid_rows: Vec<usize>,
    grid_watch: Option<Subscription>,
}

impl GraphResultView {
    pub fn new(
        results: WeakEntity<ResultsView>,
        source: GraphSource,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut view = Self {
            results,
            source_signature: 0,
            ctx: context_for_query(source.db, &source.sql),
            source,
            model: ModelState::NotNeeded,
            graph: GraphResult::default(),
            dropped_nodes: 0,
            layout: ForceLayout::new(LayoutParams::default(), layout_seed()),
            viewport: Viewport::default(),
            auto_fit: true,
            rules: load_rules(),
            visuals: Vec::new(),
            node_slot: HashMap::new(),
            selection: LinkedSelection::default(),
            hover: None,
            drag: None,
            canvas_bounds: Rc::new(Cell::new(None)),
            status: None,
            direction: ExpandDirection::Both,
            limit: 25,
            next_row: 0,
            expanding: HashSet::new(),
            show_path: false,
            path_index: 0,
            show_style: false,
            last_grid_rows: Vec::new(),
            grid_watch: None,
        };
        let source = view.source.clone();
        view.reload(source, cx);
        view
    }

    pub fn source_signature(&self) -> u64 {
        self.source_signature
    }

    /// Rebuild from a (new) result: re-run of the query or another result tab.
    pub fn reload(&mut self, source: GraphSource, cx: &mut Context<Self>) {
        self.source_signature = source.signature();
        self.ctx = context_for_query(source.db, &source.sql);
        self.source = source;
        self.layout = ForceLayout::new(LayoutParams::default(), layout_seed());
        self.selection = LinkedSelection::default();
        self.hover = None;
        self.drag = None;
        self.status = None;
        self.expanding.clear();
        self.path_index = 0;
        self.last_grid_rows.clear();
        self.grid_watch = None;
        self.model = self.initial_model_state();
        self.rebuild_graph();
        if matches!(self.model, ModelState::Loading) {
            self.load_model(cx);
        }
        // `reload` runs inside the results view's own update (the toolbar's
        // Graph control, Show Graph): subscribe to its grid once that ends.
        let signature = self.source_signature;
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = weak.update(cx, |this, cx| {
                if this.source_signature == signature {
                    this.watch_grid(cx);
                }
            });
        });
        cx.notify();
    }

    fn initial_model_state(&self) -> ModelState {
        let target = self.ctx.target;
        if !needs_catalog(target) || !super::expand::has_catalog(target) {
            return ModelState::NotNeeded;
        }
        let Some(profile) = self.source.profile.as_ref() else {
            return ModelState::NotNeeded;
        };
        match super::expand::cached_model(profile, target, self.ctx.graph_name.as_deref()) {
            Some(model) => ModelState::Ready(model),
            None if self.source.services.is_some() => ModelState::Loading,
            None => ModelState::NotNeeded,
        }
    }

    fn model(&self) -> Option<&PropertyGraph> {
        match &self.model {
            ModelState::Ready(m) => m.as_ref(),
            _ => None,
        }
    }

    fn rebuild_graph(&mut self) {
        let rows = &self.source.rows[..self.source.rows.len().min(MAX_ROWS)];
        let bindings = infer_bindings(
            &self.source.columns,
            rows.first().map(Vec::as_slice),
            self.ctx.pattern.as_ref(),
            self.model(),
        );
        let mut graph = self
            .engine_graph(rows)
            .unwrap_or_else(|| extract_graph(&self.source.columns, rows, &bindings));
        self.hide_masked(&mut graph, false);
        self.dropped_nodes = cap_nodes(&mut graph, MAX_NODES);
        self.graph = graph;
        self.next_row = self.source.rows.len();
        self.layout.sync(&self.graph, None);
        self.layout.run(warmup_ticks(self.layout.len()));
        self.auto_fit = true;
        self.refresh_visuals();
    }

    /// Take the values of masked columns out of `graph`; `fetched` as in
    /// [`GraphMasks::hide`]. Everything the view writes comes from here.
    fn hide_masked(&self, graph: &mut GraphResult, fetched: bool) {
        self.with_names(|names| self.source.masks.hide(graph, names, fetched));
    }

    fn with_names<R>(&self, f: impl FnOnce(&GraphNames<'_>) -> R) -> R {
        let pattern = self.ctx.pattern.as_ref();
        let variables = pattern.map_or(Vec::new(), |pattern| pattern.variables());
        let variables: Vec<String> = variables.into_iter().map(|own| own.name).collect();
        f(&GraphNames {
            model: self.model(),
            labels_are_tables: !needs_catalog(self.ctx.target),
            variables: &variables,
        })
    }

    /// Engines whose results need their own reader: SQL Server (duplicate
    /// column names, `$node_id` JSON and SHORTEST_PATH aggregates, read
    /// against the query text and the catalog graph) and Oracle (element
    /// ids from `VERTEX_ID`/`EDGE_ID` columns in KEY order). `None` falls
    /// back to the shared reader.
    fn engine_graph(&self, rows: &[Vec<CellValue>]) -> Option<GraphResult> {
        use sqlly_intel::graph::engines::{oracle_pgq, sqlserver};
        use sqlly_lang::graph::GraphDialect;
        let columns = &self.source.columns;
        let graph = match self.ctx.target {
            sqlly_intel::graph::GraphTarget::Native(GraphDialect::SqlServer) => {
                sqlserver::results::extract_sqlserver_graph(
                    &self.source.sql,
                    columns,
                    rows,
                    self.model()?,
                )?
            }
            sqlly_intel::graph::GraphTarget::Native(GraphDialect::OraclePgq) => {
                oracle_pgq::results::extract_graph(
                    columns,
                    rows,
                    self.ctx.pattern.as_ref()?,
                    self.model(),
                )
            }
            _ => return None,
        };
        (!graph.nodes.is_empty()).then_some(graph)
    }

    fn load_model(&mut self, cx: &mut Context<Self>) {
        let (Some(profile), Some(services)) =
            (self.source.profile.clone(), self.source.services.clone())
        else {
            return;
        };
        let target = self.ctx.target;
        let name = self.ctx.graph_name.clone();
        let signature = self.source_signature;
        cx.spawn(async move |this, cx| {
            let loaded = crate::tokio_handle()
                .spawn({
                    let profile = profile.clone();
                    let name = name.clone();
                    async move { super::expand::load_model(services, profile, target, name).await }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.source_signature != signature {
                    return;
                }
                match loaded {
                    Ok(Ok(model)) => {
                        super::expand::remember_model(
                            &profile,
                            target,
                            name.as_deref(),
                            model.clone(),
                        );
                        this.model = ModelState::Ready(model);
                        this.rebuild_graph();
                    }
                    Ok(Err(e)) => this.model = ModelState::Failed(e),
                    Err(e) => this.model = ModelState::Failed(e.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn watch_grid(&mut self, cx: &mut Context<Self>) {
        let Some(rv) = self.results.upgrade() else {
            return;
        };
        let Some(state) = rv.read(cx).grid_state_for_slot(self.source.slot, cx) else {
            return;
        };
        self.grid_watch = Some(cx.observe(&state, |this, _, cx| this.on_grid_changed(cx)));
    }

    /// Grid → graph (feature 14).
    fn on_grid_changed(&mut self, cx: &mut Context<Self>) {
        let rows = selected_result_rows(&self.results, self.source.slot, cx);
        if rows == self.last_grid_rows {
            return;
        }
        self.last_grid_rows = rows.clone();
        self.selection = LinkedSelection::from_rows(&self.graph, &rows);
        self.path_index = 0;
        cx.notify();
    }

    fn refresh_visuals(&mut self) {
        self.visuals = resolve_visuals(&self.graph, &self.rules);
        self.node_slot = self
            .graph
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.clone(), i))
            .collect();
    }

    fn visual(&self, id: &str) -> Option<&NodeVisual> {
        self.node_slot.get(id).and_then(|&i| self.visuals.get(i))
    }

    fn radius(&self, id: &str) -> f32 {
        self.visual(id).map_or(10.0, |v| v.radius)
    }

    fn set_status(&mut self, text: String, error: bool) {
        self.status = Some(Status { text, error });
    }

    // ---- interaction -------------------------------------------------

    fn local(&self, p: Point<Pixels>) -> Option<Vec2> {
        let b = self.canvas_bounds.get()?;
        Some(Vec2::new(
            f32::from(p.x - b.origin.x),
            f32::from(p.y - b.origin.y),
        ))
    }

    fn hit(&self, at: Vec2) -> Option<GraphElement> {
        let nodes = self
            .layout
            .positions()
            .map(|(id, p)| (id, p, self.radius(id)));
        if let Some(id) = self.viewport.hit_node(at, nodes) {
            return Some(GraphElement::Node(id.to_string()));
        }
        let curves = self.edge_curves();
        self.viewport
            .hit_edge(at, curves.iter().map(|(id, c)| (id.as_str(), *c)), 5.0)
            .map(|id| GraphElement::Edge(id.to_string()))
    }

    /// Screen-space curves for every drawable edge.
    fn edge_curves(&self) -> Vec<(String, [Vec2; 3])> {
        let ends: Vec<(&str, &str)> = self
            .graph
            .edges
            .iter()
            .map(|e| (e.source.as_str(), e.target.as_str()))
            .collect();
        let bends = edge_bends(&ends, 22.0 * self.viewport.zoom);
        self.graph
            .edges
            .iter()
            .zip(bends)
            .filter_map(|(e, bend)| {
                if e.source == e.target {
                    return None;
                }
                let a = self
                    .viewport
                    .world_to_screen(self.layout.position(&e.source)?);
                let b = self
                    .viewport
                    .world_to_screen(self.layout.position(&e.target)?);
                Some((e.id.clone(), edge_curve(a, b, bend)))
            })
            .collect()
    }

    fn on_mouse_down(&mut self, ev: &MouseDownEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let Some(at) = self.local(ev.position) else {
            return;
        };
        match self.hit(at) {
            Some(GraphElement::Node(id)) => {
                if ev.click_count >= 2 {
                    self.drag = None;
                    self.expand(id, cx);
                    return;
                }
                self.drag = Some(Drag::Node {
                    id,
                    last: ev.position,
                    moved: false,
                });
            }
            _ => {
                self.drag = Some(Drag::Pan {
                    last: ev.position,
                    moved: false,
                })
            }
        }
    }

    fn on_mouse_move(&mut self, ev: &MouseMoveEvent, _w: &mut Window, cx: &mut Context<Self>) {
        if let Some(drag) = self.drag.as_mut()
            && ev.dragging()
        {
            match drag {
                Drag::Pan { last, moved } => {
                    let d = ev.position - *last;
                    let dv = Vec2::new(f32::from(d.x), f32::from(d.y));
                    if *moved || dv.x.abs() + dv.y.abs() > 2.0 {
                        *moved = true;
                        *last = ev.position;
                        self.viewport.pan_by(dv);
                        self.auto_fit = false;
                        cx.notify();
                    }
                }
                Drag::Node { id, last, moved } => {
                    let d = ev.position - *last;
                    if *moved || f32::from(d.x).abs() + f32::from(d.y).abs() > 2.0 {
                        *moved = true;
                        *last = ev.position;
                        let id = id.clone();
                        if let Some(at) = self.local(ev.position) {
                            let w = self.viewport.screen_to_world(at);
                            self.layout.set_position(&id, w);
                            self.layout.reheat(0.12);
                            self.auto_fit = false;
                            cx.notify();
                        }
                    }
                }
            }
            return;
        }
        let Some(at) = self.local(ev.position) else {
            return;
        };
        let hover = self.hit(at);
        if hover != self.hover {
            self.hover = hover;
            cx.notify();
        }
    }

    fn on_mouse_up(&mut self, ev: &MouseUpEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let Some(drag) = self.drag.take() else {
            return;
        };
        let moved = match &drag {
            Drag::Pan { moved, .. } | Drag::Node { moved, .. } => *moved,
        };
        if moved {
            return;
        }
        let el = self.local(ev.position).and_then(|at| self.hit(at));
        match el {
            Some(el) => self.select_element(el, cx),
            None => {
                self.selection = LinkedSelection::default();
                self.last_grid_rows.clear();
                cx.notify();
            }
        }
    }

    fn on_scroll(&mut self, ev: &ScrollEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let delta = ev.delta.pixel_delta(px(40.0));
        let dy = f32::from(delta.y);
        if dy == 0.0 {
            return;
        }
        if let Some(anchor) = self.local(ev.position) {
            self.viewport.zoom_at((dy / 300.0).exp(), anchor);
            self.auto_fit = false;
            cx.notify();
        }
    }

    fn on_pinch(&mut self, ev: &gpui::PinchEvent, _w: &mut Window, cx: &mut Context<Self>) {
        let factor = 1.0 + ev.delta;
        if let Some(anchor) = self.local(ev.position)
            && factor > 0.0
        {
            self.viewport.zoom_at(factor, anchor);
            self.auto_fit = false;
            cx.notify();
        }
    }

    /// Graph → grid (feature 14).
    fn select_element(&mut self, el: GraphElement, cx: &mut Context<Self>) {
        self.selection = LinkedSelection::from_element(&self.graph, el, self.source.rows.len());
        if let Some(row) = self.selection.first_grid_row() {
            // The grid will echo this selection back; remember it so the echo
            // does not replace the single clicked element with its whole row.
            self.last_grid_rows = vec![row];
            let results = self.results.clone();
            let slot = self.source.slot;
            cx.defer(move |cx| select_grid_row(results, slot, row, cx));
        }
        cx.notify();
    }

    /// Expand the selected node (palette command; the same as double-clicking it).
    pub fn expand_focused(&mut self, cx: &mut Context<Self>) {
        match self.selection.focus.clone() {
            Some(GraphElement::Node(id)) => self.expand(id, cx),
            _ => {
                self.set_status(tr("graph.result_view.expand.select_node"), false);
                cx.notify();
            }
        }
    }

    pub fn fit(&mut self, cx: &mut Context<Self>) {
        self.auto_fit = true;
        cx.notify();
    }

    fn relayout(&mut self, cx: &mut Context<Self>) {
        self.layout.relayout();
        self.layout.run(warmup_ticks(self.layout.len()));
        self.auto_fit = true;
        cx.notify();
    }

    /// Expand on double-click (feature 11).
    fn expand(&mut self, id: String, cx: &mut Context<Self>) {
        if self.expanding.contains(&id) {
            return;
        }
        let Some(node) = self.graph.node(&id).cloned() else {
            return;
        };
        let (Some(profile), Some(services)) =
            (self.source.profile.clone(), self.source.services.clone())
        else {
            self.set_status(tr("graph.result_view.expand.no_connection"), true);
            cx.notify();
            return;
        };
        if matches!(self.model, ModelState::Loading) {
            self.set_status(tr("graph.result_view.expand.loading_model"), false);
            cx.notify();
            return;
        }
        let target = self.ctx.target;
        let model = match (&self.model, needs_catalog(target)) {
            (_, false) => Some(PropertyGraph::new(
                self.ctx.graph_name.as_deref().unwrap_or_default(),
            )),
            (ModelState::Ready(m), true) => m.clone(),
            (ModelState::Failed(e), true) => {
                self.set_status(
                    tr_format(
                        "graph.result_view.expand.model_failed",
                        &[("error", e.as_str())],
                    ),
                    true,
                );
                cx.notify();
                return;
            }
            _ => None,
        };
        if self.with_names(|names| self.source.masks.key_is_masked(&node, names)) {
            self.set_status(blocker_text(&ExpandBlocker::NoKey), true);
            cx.notify();
            return;
        }
        let node = without_hidden(node);
        let req = match expand_request_for_node(
            &node,
            target,
            model.as_ref(),
            self.direction,
            self.limit,
        ) {
            Ok(r) => r,
            Err(blocker) => {
                self.set_status(blocker_text(&blocker), true);
                cx.notify();
                return;
            }
        };
        let Some(model) = model else {
            self.set_status(blocker_text(&ExpandBlocker::NoGraphModel), true);
            cx.notify();
            return;
        };
        self.expanding.insert(id.clone());
        self.set_status(tr("graph.result_view.expand.running"), false);
        cx.notify();
        let signature = self.source_signature;
        cx.spawn(async move |this, cx| {
            let result = crate::tokio_handle()
                .spawn(async move {
                    super::expand::run_expand(services, profile, target, model, req).await
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.expanding.remove(&id);
                if this.source_signature != signature {
                    return;
                }
                // A mask may have been set while the rows were on their way.
                if let Some(results) = this.results.upgrade() {
                    this.source.masks = results.read(cx).graph_masks(this.source.slot);
                }
                match result {
                    Ok(Ok(parts)) => this.apply_expansion(&id, parts),
                    Ok(Err(e)) => this.set_status(
                        tr_format("graph.result_view.expand.failed", &[("error", e.as_str())]),
                        true,
                    ),
                    Err(e) => this.set_status(
                        tr_format(
                            "graph.result_view.expand.failed",
                            &[("error", e.to_string().as_str())],
                        ),
                        true,
                    ),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_expansion(&mut self, anchor: &str, mut parts: Vec<(GraphResult, usize)>) {
        for (part, _) in &mut parts {
            self.hide_masked(part, true);
        }
        let room = MAX_NODES.saturating_sub(self.graph.nodes.len());
        let outcome = merge_expansion(&mut self.graph, parts, &mut self.next_row);
        if outcome.new_nodes.len() > room {
            self.dropped_nodes += cap_nodes(&mut self.graph, MAX_NODES);
        }
        self.layout.sync(&self.graph, Some(anchor));
        self.refresh_visuals();
        let text = if outcome.is_empty() {
            tr("graph.result_view.expand.nothing_new")
        } else {
            tr_format(
                "graph.result_view.expand.added",
                &[
                    ("nodes", outcome.new_nodes.len()),
                    ("edges", outcome.new_edges.len()),
                ],
            )
        };
        self.set_status(text, false);
    }

    fn update_style(
        &mut self,
        label: &str,
        f: impl FnOnce(&mut sqlly_intel::graph::view::LabelStyle),
        cx: &mut Context<Self>,
    ) {
        self.rules.update_label(label, f);
        save_rules(&self.rules);
        self.refresh_visuals();
        cx.notify();
    }

    fn set_size_by(&mut self, by: Option<String>, cx: &mut Context<Self>) {
        self.rules.size_by = by;
        save_rules(&self.rules);
        self.refresh_visuals();
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        let results = self.results.clone();
        cx.defer(move |cx| {
            if let Some(rv) = results.upgrade() {
                rv.update(cx, |rv, cx| {
                    rv.graph_panel = None;
                    cx.notify();
                });
            }
        });
    }

    // ---- frame -------------------------------------------------------

    fn prepare_frame(&mut self, bounds: Bounds<Pixels>) -> (Frame, bool) {
        let running = step_frame(&mut self.layout);
        let screen = Vec2::new(f32::from(bounds.size.width), f32::from(bounds.size.height));
        if self.auto_fit
            && let Some(world) = self.layout.bounds()
        {
            self.viewport.fit(world.inflate(30.0), screen, 24.0);
        }
        (self.frame(screen), running)
    }

    fn frame(&self, screen: Vec2) -> Frame {
        let zoom = self.viewport.zoom;
        let dims = self.selection.dims_others();
        let hover_hood = match (&self.hover, dims) {
            (Some(GraphElement::Node(id)), false) => Some(neighborhood(&self.graph, id)),
            _ => None,
        };
        let on_screen = |p: Vec2, r: f32| {
            p.x + r >= 0.0 && p.y + r >= 0.0 && p.x - r <= screen.x && p.y - r <= screen.y
        };
        let mut nodes = Vec::with_capacity(self.graph.nodes.len());
        let visible_estimate = self
            .layout
            .positions()
            .filter(|(_, p)| on_screen(self.viewport.world_to_screen(*p), 0.0))
            .count();
        let captions_on = zoom >= 0.55 && visible_estimate <= 400;
        for (id, p) in self.layout.positions() {
            let Some(v) = self.visual(id) else {
                continue;
            };
            let c = self.viewport.world_to_screen(p);
            let r = (v.radius * zoom).max(2.5);
            if !on_screen(c, r + 60.0) {
                continue;
            }
            let selected = self.selection.has_node(id);
            let hovered = matches!(&self.hover, Some(GraphElement::Node(h)) if h == id);
            let dim =
                (dims && !selected) || hover_hood.as_ref().is_some_and(|(n, _)| !n.contains(id));
            let emphasized = selected || hovered;
            nodes.push(NodePaint {
                center: c,
                r,
                fill: slot_color(v.color),
                icon: (r >= 8.0)
                    .then(|| icon_asset(v.icon))
                    .flatten()
                    .map(|i| i.path()),
                ring: if self.expanding.contains(id) {
                    Some(Theme::accent())
                } else if emphasized {
                    Some(Theme::text())
                } else {
                    None
                },
                pinned: self.layout.is_pinned(id),
                dim,
                caption: (captions_on || emphasized).then(|| v.caption.clone()),
            });
        }
        let curves = self.edge_curves();
        let edge_labels_on = zoom >= 0.9 && curves.len() <= 300;
        let mut edges = Vec::with_capacity(curves.len());
        for (id, curve) in curves {
            let Some(e) = self.graph.edge(&id) else {
                continue;
            };
            let selected = self.selection.has_edge(&id);
            let hovered = matches!(&self.hover, Some(GraphElement::Edge(h)) if *h == id);
            let dim =
                (dims && !selected) || hover_hood.as_ref().is_some_and(|(_, es)| !es.contains(&id));
            let rs = self.radius(&e.source) * zoom;
            let rt = self.radius(&e.target) * zoom;
            edges.push(EdgePaint {
                curve,
                trim: (rs, rt + 1.0),
                color: if selected || hovered {
                    Theme::accent()
                } else {
                    Theme::text_dim()
                },
                width: if selected || hovered { 2.2 } else { 1.2 },
                dim,
                label: (edge_labels_on || selected || hovered)
                    .then(|| e.label.clone())
                    .flatten(),
            });
        }
        let loops = self
            .graph
            .edges
            .iter()
            .filter(|e| e.source == e.target)
            .filter_map(|e| {
                let p = self
                    .viewport
                    .world_to_screen(self.layout.position(&e.source)?);
                Some((p, self.radius(&e.source) * zoom))
            })
            .collect();
        Frame {
            nodes,
            edges,
            loops,
            zoom,
        }
    }

    // ---- chrome ------------------------------------------------------

    fn toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let entity = cx.entity();
        let direction_label = tr(direction_key(self.direction));
        let dir_entity = entity.clone();
        let current_dir = self.direction;
        let direction_menu = Button::new("graph-direction")
            .label(tr_format(
                "graph.result_view.toolbar.direction",
                &[("direction", direction_label.as_str())],
            ))
            .ghost()
            .xsmall()
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                for d in [
                    ExpandDirection::Both,
                    ExpandDirection::Outgoing,
                    ExpandDirection::Incoming,
                ] {
                    let e = dir_entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(tr(direction_key(d)))
                            .checked(d == current_dir)
                            .on_click(move |_, _, app| {
                                e.update(app, |this, cx| {
                                    this.direction = d;
                                    cx.notify();
                                })
                            }),
                    );
                }
                menu
            });
        let limit_entity = entity.clone();
        let current_limit = self.limit;
        let limit_menu = Button::new("graph-limit")
            .label(tr_format(
                "graph.result_view.toolbar.limit",
                &[("count", current_limit)],
            ))
            .ghost()
            .xsmall()
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                for n in LIMIT_CHOICES {
                    let e = limit_entity.clone();
                    menu = menu.item(
                        PopupMenuItem::new(tr_format(
                            "graph.result_view.toolbar.limit_choice",
                            &[("count", n)],
                        ))
                        .checked(n == current_limit)
                        .on_click(move |_, _, app| {
                            e.update(app, |this, cx| {
                                this.limit = n;
                                cx.notify();
                            })
                        }),
                    );
                }
                menu
            });
        let size_entity = entity.clone();
        let size_choices = numeric_properties(&self.graph, None);
        let current_size = self.rules.size_by.clone();
        let size_menu = Button::new("graph-size-by")
            .label(tr_format(
                "graph.result_view.toolbar.size_by",
                &[("property", size_by_label(current_size.as_deref()).as_str())],
            ))
            .ghost()
            .xsmall()
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu;
                let mut choices: Vec<Option<String>> = vec![None, Some(SIZE_BY_DEGREE.to_string())];
                choices.extend(size_choices.iter().cloned().map(Some));
                for c in choices {
                    let e = size_entity.clone();
                    let checked = c == current_size;
                    menu = menu.item(
                        PopupMenuItem::new(size_by_label(c.as_deref()))
                            .checked(checked)
                            .on_click(move |_, _, app| {
                                let c = c.clone();
                                e.update(app, |this, cx| this.set_size_by(c, cx))
                            }),
                    );
                }
                menu
            });
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(2.0)))
            .px(px(s(6.0)))
            .min_h(px(Theme::bar_height(1.7)))
            .border_b_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .child(
                Button::new("graph-fit")
                    .label(tr("graph.result_view.toolbar.fit"))
                    .ghost()
                    .xsmall()
                    .on_click(cx.listener(|this, _, _, cx| this.fit(cx))),
            )
            .child(
                Button::new("graph-relayout")
                    .label(tr("graph.result_view.toolbar.relayout"))
                    .ghost()
                    .xsmall()
                    .on_click(cx.listener(|this, _, _, cx| this.relayout(cx))),
            )
            .child(direction_menu)
            .child(limit_menu)
            .child(size_menu)
            .child(
                Button::new("graph-style")
                    .label(tr("graph.result_view.toolbar.style"))
                    .ghost()
                    .xsmall()
                    .selected(self.show_style)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_style = !this.show_style;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("graph-path")
                    .label(tr("graph.result_view.toolbar.path"))
                    .ghost()
                    .xsmall()
                    .selected(self.show_path)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_path = !this.show_path;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("graph-close")
                    .icon(
                        gpui_component::Icon::empty()
                            .path(crate::icon_catalog::AppIcon::Close.path()),
                    )
                    .ghost()
                    .xsmall()
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            )
            .into_any_element()
    }

    fn status_bar(&self) -> AnyElement {
        let s = Theme::scaled;
        let mut parts = vec![tr_format(
            "graph.result_view.status.counts",
            &[
                ("nodes", self.graph.nodes.len()),
                ("edges", self.graph.edges.len()),
            ],
        )];
        if self.dropped_nodes > 0 {
            parts.push(tr_format(
                "graph.result_view.status.capped",
                &[("count", self.dropped_nodes)],
            ));
        }
        if self.source.rows.len() > MAX_ROWS {
            parts.push(tr_format(
                "graph.result_view.status.rows_capped",
                &[("count", MAX_ROWS)],
            ));
        }
        match &self.model {
            ModelState::Loading => parts.push(tr("graph.result_view.status.loading_model")),
            ModelState::Ready(Some(g)) => parts.push(tr_format(
                "graph.result_view.status.graph_name",
                &[("name", g.name.as_str())],
            )),
            _ => {}
        }
        let (text_color, extra) = match &self.status {
            Some(st) if st.error => (Theme::love(), Some(st.text.clone())),
            Some(st) => (Theme::text_dim(), Some(st.text.clone())),
            None => (Theme::text_dim(), None),
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(10.0)))
            .px(px(s(8.0)))
            .h(px(Theme::bar_height(1.5)))
            .border_t_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .text_size(px(Theme::font_size_ratio(0.88)))
            .text_color(Theme::text_dim())
            .child(parts.join(" · "))
            .children(extra.map(|t| div().text_color(text_color).child(t)))
            .into_any_element()
    }

    /// Properties of the hovered (else focused) element, top-left.
    fn inspector(&self) -> Option<AnyElement> {
        let el = self
            .hover
            .clone()
            .or_else(|| self.selection.focus.clone())?;
        let s = Theme::scaled;
        let (title, subtitle, props) = match &el {
            GraphElement::Node(id) => {
                let n = self.graph.node(id)?;
                let v = self.visual(id)?;
                let (inn, out) = self.graph.degree(id);
                (
                    v.caption.clone(),
                    tr_format(
                        "graph.result_view.inspector.node",
                        &[
                            ("label", n.labels.join(", ")),
                            ("in", inn.to_string()),
                            ("out", out.to_string()),
                        ],
                    ),
                    &n.properties,
                )
            }
            GraphElement::Edge(id) => {
                let e = self.graph.edge(id)?;
                let cap = |nid: &str| {
                    self.visual(nid)
                        .map_or(nid.to_string(), |v| v.caption.clone())
                };
                (
                    e.label.clone().unwrap_or_default(),
                    tr_format(
                        "graph.result_view.inspector.edge",
                        &[("source", cap(&e.source)), ("target", cap(&e.target))],
                    ),
                    &e.properties,
                )
            }
        };
        Some(
            div()
                .absolute()
                .top(px(s(8.0)))
                .left(px(s(8.0)))
                .max_w(px(s(280.0)))
                .p(px(s(8.0)))
                .rounded(px(s(6.0)))
                .border_1()
                .border_color(Theme::border())
                .bg(Theme::popover_bg())
                .text_size(px(Theme::font_size_ratio(0.88)))
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text())
                        .child(title),
                )
                .child(div().text_color(Theme::text_dim()).child(subtitle))
                .children(props.iter().take(12).map(|(k, v)| {
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(4.0))
                        .child(div().text_color(Theme::text_dim()).child(format!("{k}:")))
                        .child(
                            div()
                                .text_color(Theme::text())
                                .child(sqlly_intel::graph::view::style::value_text(v)),
                        )
                }))
                .into_any_element(),
        )
    }

    /// Legend + per-label style controls (feature 13).
    fn style_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let entity = cx.entity();
        let mut panel = div()
            .id("graph-style-panel")
            .w(px(s(250.0)))
            .h_full()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .p(px(s(8.0)))
            .border_l_1()
            .border_color(Theme::border())
            .bg(Theme::panel_bg())
            .overflow_y_scroll()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(tr("graph.result_view.style.title")),
            );
        let entries = legend(&self.graph, &self.rules);
        if entries.is_empty() {
            panel = panel.child(
                div()
                    .text_color(Theme::text_dim())
                    .child(tr("graph.result_view.style.no_labels")),
            );
        }
        for (k, entry) in entries.into_iter().enumerate() {
            let label = entry.label.clone();
            let style = self.rules.label(&label).cloned().unwrap_or_default();
            let color_entity = entity.clone();
            let color_label = label.clone();
            let color_button = Button::new(SharedString::from(format!("graph-style-color-{k}")))
                .label(tr("graph.result_view.style.color"))
                .ghost()
                .xsmall()
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu.item(
                        PopupMenuItem::new(tr("graph.result_view.style.automatic")).on_click({
                            let e = color_entity.clone();
                            let l = color_label.clone();
                            move |_, _, app| {
                                e.update(app, |this, cx| {
                                    this.update_style(&l, |s| s.color = None, cx)
                                })
                            }
                        }),
                    );
                    for slot in 0..PALETTE_LEN {
                        let e = color_entity.clone();
                        let l = color_label.clone();
                        menu = menu.item(
                            PopupMenuItem::element(move |_, _| {
                                div()
                                    .flex()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .size(px(12.0))
                                            .rounded_full()
                                            .bg(slot_color(Some(slot))),
                                    )
                                    .child(tr_format(
                                        "graph.result_view.style.color_choice",
                                        &[("number", slot + 1)],
                                    ))
                            })
                            .on_click(move |_, _, app| {
                                e.update(app, |this, cx| {
                                    this.update_style(&l, |s| s.color = Some(slot), cx)
                                })
                            }),
                        );
                    }
                    menu
                });
            let icon_entity = entity.clone();
            let icon_label_name = label.clone();
            let current_icon = entry.icon;
            let icon_button = Button::new(SharedString::from(format!("graph-style-icon-{k}")))
                .label(icon_label(current_icon))
                .ghost()
                .xsmall()
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu;
                    for icon in NodeIcon::ALL {
                        let e = icon_entity.clone();
                        let l = icon_label_name.clone();
                        menu = menu.item(
                            PopupMenuItem::new(icon_label(icon))
                                .checked(icon == current_icon)
                                .on_click(move |_, _, app| {
                                    e.update(app, |this, cx| {
                                        this.update_style(&l, |s| s.icon = Some(icon), cx)
                                    })
                                }),
                        );
                    }
                    menu
                });
            let caption_entity = entity.clone();
            let caption_label = label.clone();
            let caption_choices = property_names(&self.graph, Some(&label));
            let current_caption = style.caption.clone();
            let caption_button =
                Button::new(SharedString::from(format!("graph-style-caption-{k}")))
                    .label(tr_format(
                        "graph.result_view.style.caption",
                        &[(
                            "property",
                            current_caption
                                .clone()
                                .unwrap_or_else(|| tr("graph.result_view.style.automatic")),
                        )],
                    ))
                    .ghost()
                    .xsmall()
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu.item(
                            PopupMenuItem::new(tr("graph.result_view.style.automatic"))
                                .checked(current_caption.is_none())
                                .on_click({
                                    let e = caption_entity.clone();
                                    let l = caption_label.clone();
                                    move |_, _, app| {
                                        e.update(app, |this, cx| {
                                            this.update_style(&l, |s| s.caption = None, cx)
                                        })
                                    }
                                }),
                        );
                        for p in caption_choices.iter() {
                            let p = p.to_string();
                            let e = caption_entity.clone();
                            let l = caption_label.clone();
                            let checked = current_caption.as_deref() == Some(p.as_str());
                            menu =
                                menu.item(PopupMenuItem::new(p.clone()).checked(checked).on_click(
                                    move |_, _, app| {
                                        let p = p.clone();
                                        e.update(app, |this, cx| {
                                            this.update_style(&l, |s| s.caption = Some(p), cx)
                                        })
                                    },
                                ));
                        }
                        menu
                    });
            let size_entity = entity.clone();
            let size_label = label.clone();
            let size_choices = numeric_properties(&self.graph, Some(&label));
            let current_size = style.size_by.clone();
            let size_button = Button::new(SharedString::from(format!("graph-style-size-{k}")))
                .label(tr_format(
                    "graph.result_view.toolbar.size_by",
                    &[("property", size_by_label(current_size.as_deref()))],
                ))
                .ghost()
                .xsmall()
                .dropdown_menu(move |menu, _, _| {
                    let mut menu = menu;
                    let mut choices: Vec<Option<String>> =
                        vec![None, Some(SIZE_BY_DEGREE.to_string())];
                    choices.extend(size_choices.iter().cloned().map(Some));
                    for c in choices {
                        let e = size_entity.clone();
                        let l = size_label.clone();
                        let checked = c == current_size;
                        menu = menu.item(
                            PopupMenuItem::new(size_by_label(c.as_deref()))
                                .checked(checked)
                                .on_click(move |_, _, app| {
                                    let c = c.clone();
                                    e.update(app, |this, cx| {
                                        this.update_style(&l, |s| s.size_by = c, cx)
                                    })
                                }),
                        );
                    }
                    menu
                });
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .pb(px(s(6.0)))
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(s(6.0)))
                            .child(
                                div()
                                    .size(px(s(12.0)))
                                    .rounded_full()
                                    .bg(slot_color(Some(entry.color))),
                            )
                            .child(div().text_color(Theme::text()).child(entry.label.clone()))
                            .child(div().text_color(Theme::text_dim()).child(tr_format(
                                "graph.result_view.style.count",
                                &[("count", entry.count)],
                            ))),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .gap(px(2.0))
                            .child(color_button)
                            .child(icon_button)
                            .child(caption_button)
                            .child(size_button),
                    ),
            );
        }
        panel.into_any_element()
    }

    fn path_chains(&self) -> Vec<PathChain> {
        if self.selection.rows.is_empty() {
            return all_chains(&self.graph);
        }
        self.selection
            .rows
            .iter()
            .flat_map(|r| chains_for_row(&self.graph, *r))
            .collect()
    }

    fn path_strip(&self, cx: &mut Context<Self>) -> AnyElement {
        let chains = self.path_chains();
        let select_entity = cx.entity();
        let step_entity = cx.entity();
        let colors: HashMap<String, Hsla> = self
            .graph
            .nodes
            .iter()
            .filter_map(|n| Some((n.id.clone(), slot_color(self.visual(&n.id)?.color))))
            .collect();
        super::path_view::render_path_strip(
            &chains,
            self.path_index,
            &|id| colors.get(id).copied().unwrap_or_else(Theme::text_dim),
            &self.selection,
            Rc::new(move |el, _, app| {
                select_entity.update(app, |this, cx| this.select_element(el, cx));
            }),
            Rc::new(move |delta, _, app| {
                step_entity.update(app, |this, cx| {
                    let n = this.path_chains().len().max(1) as isize;
                    let i = (this.path_index as isize + delta).rem_euclid(n);
                    this.path_index = i as usize;
                    cx.notify();
                });
            }),
        )
    }
}

fn direction_key(d: ExpandDirection) -> &'static str {
    match d {
        ExpandDirection::Both => "graph.result_view.direction.both",
        ExpandDirection::Outgoing => "graph.result_view.direction.outgoing",
        ExpandDirection::Incoming => "graph.result_view.direction.incoming",
    }
}

fn size_by_label(by: Option<&str>) -> String {
    match by {
        None => tr("graph.result_view.size.none"),
        Some(SIZE_BY_DEGREE) => tr("graph.result_view.size.degree"),
        Some(p) => p.to_string(),
    }
}

fn blocker_text(b: &ExpandBlocker) -> String {
    match b {
        ExpandBlocker::UnknownVertexTable(t) => tr_format(
            "graph.result_view.expand.unknown_vertex",
            &[("table", t.as_str())],
        ),
        ExpandBlocker::NoGraphModel => tr("graph.result_view.expand.no_model"),
        ExpandBlocker::NoKey => tr("graph.result_view.expand.no_key"),
    }
}

/// Keep the first `max` nodes (and the edges and paths among them).
/// Returns how many nodes were dropped.
fn cap_nodes(graph: &mut GraphResult, max: usize) -> usize {
    if graph.nodes.len() <= max {
        return 0;
    }
    let dropped = graph.nodes.len() - max;
    graph.nodes.truncate(max);
    let keep: HashSet<String> = graph.nodes.iter().map(|n| n.id.clone()).collect();
    graph
        .edges
        .retain(|e| keep.contains(&e.source) && keep.contains(&e.target));
    graph
        .paths
        .retain(|p| p.nodes.iter().all(|n| keep.contains(n)));
    graph.reindex();
    dropped
}

// ---- painting ----------------------------------------------------------

struct NodePaint {
    center: Vec2,
    r: f32,
    fill: Hsla,
    icon: Option<&'static str>,
    ring: Option<Hsla>,
    pinned: bool,
    dim: bool,
    caption: Option<String>,
}

struct EdgePaint {
    curve: [Vec2; 3],
    /// Pixels to trim at the (source, target) ends so lines meet the discs.
    trim: (f32, f32),
    color: Hsla,
    width: f32,
    dim: bool,
    label: Option<String>,
}

struct Frame {
    nodes: Vec<NodePaint>,
    edges: Vec<EdgePaint>,
    loops: Vec<(Vec2, f32)>,
    zoom: f32,
}

const DIM: f32 = 0.18;

fn paint_frame(frame: &Frame, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    window.paint_quad(gpui::fill(bounds, Theme::bg()));
    let ox = f32::from(bounds.origin.x);
    let oy = f32::from(bounds.origin.y);
    let at = |p: Vec2| point(px(p.x + ox), px(p.y + oy));
    let text_system = window.text_system().clone();
    let font = Theme::ui_font();
    let shape = |text: &str, color: Hsla, fs: f32| {
        let run = TextRun {
            len: text.len(),
            color,
            font: font.clone(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        text_system.shape_line(text.to_owned().into(), px(fs), &[run], None)
    };
    let fs = (Theme::font_size() * 0.82).clamp(9.0, 14.0);

    for e in &frame.edges {
        let color = if e.dim { e.color.opacity(DIM) } else { e.color };
        let c = e.curve;
        let len = c[0].dist(c[2]);
        if len < 1.0 {
            continue;
        }
        // Trim to the node discs by curve parameter (close enough for the
        // gentle bends used here).
        let t0 = (e.trim.0 / len).clamp(0.0, 0.45);
        let t1 = 1.0 - (e.trim.1 / len).clamp(0.0, 0.45);
        let mut path = gpui::PathBuilder::stroke(px(e.width));
        const STEPS: usize = 10;
        for k in 0..=STEPS {
            let t = t0 + (t1 - t0) * k as f32 / STEPS as f32;
            let p = at(curve_point(c, t));
            if k == 0 {
                path.move_to(p);
            } else {
                path.line_to(p);
            }
        }
        if let Ok(p) = path.build() {
            window.paint_path(p, color);
        }
        // Arrowhead at the target end.
        let tip = curve_point(c, t1);
        let dir = curve_tangent(c, t1);
        let dl = dir.len();
        if dl > 1e-3 {
            let (ux, uy) = (dir.x / dl, dir.y / dl);
            let al = (7.0 * frame.zoom.sqrt()).clamp(4.0, 10.0);
            let aw = al * 0.5;
            let base = Vec2::new(tip.x - ux * al, tip.y - uy * al);
            let mut head = gpui::PathBuilder::fill();
            head.move_to(at(tip));
            head.line_to(at(Vec2::new(base.x - uy * aw, base.y + ux * aw)));
            head.line_to(at(Vec2::new(base.x + uy * aw, base.y - ux * aw)));
            head.close();
            if let Ok(p) = head.build() {
                window.paint_path(p, color);
            }
        }
        if let Some(label) = &e.label {
            let mid = curve_point(c, 0.5);
            let line = shape(
                label,
                if e.dim {
                    Theme::text_dim().opacity(DIM)
                } else {
                    Theme::text_dim()
                },
                fs * 0.92,
            );
            let w = f32::from(line.width);
            let _ = line.paint(
                at(Vec2::new(mid.x - w / 2.0, mid.y - fs * 1.3)),
                px(fs * 1.3),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
    for (p, r) in &frame.loops {
        let lr = (r * 0.8).max(5.0);
        let center = Vec2::new(p.x, p.y - r - lr * 0.6);
        let mut path = gpui::PathBuilder::stroke(px(1.2));
        for k in 0..=16 {
            let a = k as f32 / 16.0 * std::f32::consts::TAU;
            let q = at(Vec2::new(center.x + lr * a.cos(), center.y + lr * a.sin()));
            if k == 0 {
                path.move_to(q);
            } else {
                path.line_to(q);
            }
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, Theme::text_dim());
        }
    }
    for n in &frame.nodes {
        let alpha = if n.dim { DIM } else { 1.0 };
        let d = n.r * 2.0;
        let ring_w = if n.ring.is_some() { 2.5 } else { 1.0 };
        window.paint_quad(PaintQuad {
            bounds: Bounds {
                origin: at(Vec2::new(n.center.x - n.r, n.center.y - n.r)),
                size: size(px(d), px(d)),
            },
            background: n.fill.opacity(alpha).into(),
            border_color: n.ring.unwrap_or(Theme::bg()).opacity(alpha),
            border_widths: Edges::all(px(ring_w)),
            corner_radii: Corners::all(px(n.r)),
            border_style: Default::default(),
        });
        if n.pinned && n.r >= 6.0 {
            let pr = 2.5;
            window.paint_quad(PaintQuad {
                bounds: Bounds {
                    origin: at(Vec2::new(
                        n.center.x + n.r * 0.6 - pr,
                        n.center.y - n.r * 0.6 - pr,
                    )),
                    size: size(px(pr * 2.0), px(pr * 2.0)),
                },
                background: Theme::text().opacity(alpha).into(),
                border_color: gpui::transparent_black(),
                border_widths: Edges::default(),
                corner_radii: Corners::all(px(pr)),
                border_style: Default::default(),
            });
        }
        if let Some(icon) = n.icon {
            let side = n.r * 1.1;
            let _ = window.paint_svg(
                Bounds {
                    origin: at(Vec2::new(n.center.x - side / 2.0, n.center.y - side / 2.0)),
                    size: size(px(side), px(side)),
                },
                SharedString::from(icon),
                None,
                TransformationMatrix::unit(),
                on_slot_color(n.fill).opacity(alpha),
                cx,
            );
        }
        if let Some(caption) = &n.caption {
            let line = shape(caption, Theme::text().opacity(alpha), fs);
            let w = f32::from(line.width);
            let _ = line.paint(
                at(Vec2::new(n.center.x - w / 2.0, n.center.y + n.r + 2.0)),
                px(fs * 1.3),
                TextAlign::Left,
                None,
                window,
                cx,
            );
        }
    }
}

impl Render for GraphResultView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.grid_watch.is_none() {
            self.watch_grid(cx);
        }
        let entity = cx.entity();
        let bounds_cell = self.canvas_bounds.clone();
        let canvas_el = canvas(
            move |bounds, window, cx| {
                bounds_cell.set(Some(bounds));
                let (frame, running) = entity.update(cx, |this, _| this.prepare_frame(bounds));
                if running {
                    window.request_animation_frame();
                }
                frame
            },
            move |bounds, frame, window, cx| {
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    paint_frame(&frame, bounds, window, cx)
                })
            },
        )
        .size_full();
        let empty = self.graph.is_empty();
        let mut body = div()
            .id("graph-canvas")
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .cursor(match &self.drag {
                Some(Drag::Pan { moved: true, .. }) => gpui::CursorStyle::ClosedHand,
                Some(Drag::Node { .. }) => gpui::CursorStyle::ClosedHand,
                _ if self.hover.is_some() => gpui::CursorStyle::PointingHand,
                _ => gpui::CursorStyle::OpenHand,
            })
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, _| this.drag = None),
            )
            .on_scroll(cx.listener(Self::on_scroll))
            .on_pinch(cx.listener(Self::on_pinch))
            .child(canvas_el);
        if empty {
            // The sentence sits in a full-width (capped) box so it wraps
            // inside the pane. As a bare text child of a centring flex row
            // it kept its one-line width and spilled past both edges, and
            // the canvas's overflow clip cut off its start.
            body = body.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p(px(Theme::scaled(24.0)))
                    .text_color(Theme::text_dim())
                    .child(
                        div()
                            .w_full()
                            .max_w(px(Theme::scaled(560.0)))
                            .min_w_0()
                            .text_center()
                            .child(tr("graph.result_view.empty")),
                    ),
            );
        } else if let Some(card) = self.inspector() {
            body = body.child(card);
        }
        let style = self.show_style.then(|| self.style_panel(cx));
        let path = self.show_path.then(|| self.path_strip(cx));
        div()
            .id("graph-result-view")
            .flex()
            .flex_col()
            .size_full()
            .bg(Theme::bg())
            .text_color(Theme::text())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .child(self.toolbar(cx))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_1()
                    .min_h_0()
                    .child(body)
                    .children(style),
            )
            .children(path)
            .child(self.status_bar())
    }
}

// ---- results-pane hooks -----------------------------------------------

/// Graph commands registered in the command palette (`command_palette.rs`)
/// and dispatched to [`ResultsView::run_graph_palette_command`].
pub const PALETTE_COMMANDS: [&str; 4] = [
    "results.showGraph",
    "results.showGrid",
    "results.graphExpandNode",
    "results.graphFit",
];

pub fn is_palette_command(id: &str) -> bool {
    PALETTE_COMMANDS.contains(&id)
}

thread_local! {
    /// `looks_like_graph` answers by (results view, slot, signature).
    static LOOKS_LIKE: std::cell::RefCell<HashMap<(gpui::EntityId, usize, u64), bool>> =
        std::cell::RefCell::new(HashMap::new());
}

impl ResultsView {
    /// The active result set as a graph source.
    fn graph_source(&self, slot: usize) -> Option<GraphSource> {
        let rs = self.result_set_at(slot)?;
        let rows: Vec<Vec<CellValue>> = rs.rows.iter().take(MAX_ROWS + 1).cloned().collect();
        let sql = self.query_sql().unwrap_or_default().to_string();
        let signature = signature(slot, &rs.columns, &rows, &sql) ^ self.mask_revision;
        let rows = self.hide_masked(slot, rows);
        let (profile, services) = self.graph_connection();
        Some(GraphSource {
            slot,
            columns: rs.columns.clone(),
            rows: Arc::new(rows),
            sql,
            signature,
            db: self.source_db_type(),
            profile,
            services,
            masks: self.graph_masks(slot),
        })
    }

    /// Whether result `slot` reads as a graph (cached per result).
    pub(crate) fn slot_looks_like_graph(&self, slot: usize, cx: &Context<Self>) -> bool {
        let Some(rs) = self.result_set_at(slot) else {
            return false;
        };
        if rs.columns.is_empty() {
            return false;
        }
        let sql = self.query_sql().unwrap_or_default();
        let key = (
            cx.entity_id(),
            slot,
            signature(slot, &rs.columns, &rs.rows, sql),
        );
        if let Some(hit) = LOOKS_LIKE.with(|m| m.borrow().get(&key).copied()) {
            return hit;
        }
        let yes = looks_like_graph(
            &rs.columns,
            rs.rows.first().map(Vec::as_slice),
            sql,
            self.source_db_type(),
        );
        LOOKS_LIKE.with(|m| {
            let mut m = m.borrow_mut();
            if m.len() > 256 {
                m.clear();
            }
            m.insert(key, yes);
        });
        yes
    }

    /// Open the graph beside the grid for result `slot` (or refresh it).
    pub(crate) fn open_graph_panel(&mut self, slot: usize, cx: &mut Context<Self>) {
        let Some(source) = self.graph_source(slot) else {
            return;
        };
        match &self.graph_panel {
            Some(panel) => {
                let view = panel.view.clone();
                view.update(cx, |v, cx| v.reload(source, cx));
            }
            None => {
                let weak = cx.weak_entity();
                let view = cx.new(|cx| GraphResultView::new(weak, source, cx));
                self.graph_panel = Some(GraphPanel { view });
            }
        }
        cx.notify();
    }

    /// Run one of [`PALETTE_COMMANDS`].
    pub(crate) fn run_graph_palette_command(&mut self, id: &str, cx: &mut Context<Self>) {
        match id {
            "results.showGraph" => self.open_graph_panel(self.active_tab_index(), cx),
            "results.showGrid" => {
                self.graph_panel = None;
                cx.notify();
            }
            "results.graphExpandNode" => {
                if let Some(panel) = &self.graph_panel {
                    panel.view.update(cx, |v, cx| v.expand_focused(cx));
                }
            }
            "results.graphFit" => {
                if let Some(panel) = &self.graph_panel {
                    panel.view.update(cx, |v, cx| v.fit(cx));
                }
            }
            _ => {}
        }
    }

    pub(crate) fn toggle_graph_panel(&mut self, cx: &mut Context<Self>) {
        if self.graph_panel.take().is_none() {
            self.open_graph_panel(self.active_tab_index(), cx);
        }
        cx.notify();
    }

    /// The results toolbar's Graph control (shown when the active result
    /// reads as a graph, or while the graph is open).
    pub(crate) fn render_graph_control(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let open = self.graph_panel.is_some();
        if !open && !self.slot_looks_like_graph(self.active_tab_index(), cx) {
            return None;
        }
        let tip = tr(if open {
            "graph.result_view.toolbar_hide_tooltip"
        } else {
            "graph.result_view.toolbar_show_tooltip"
        });
        Some(
            div()
                .id("graph-toggle")
                .px(px(Theme::scaled(10.0)))
                .h_full()
                .flex()
                .items_center()
                .cursor_pointer()
                .font(Theme::ui_font())
                .text_size(px(Theme::font_size()))
                .font_weight(FontWeight::MEDIUM)
                .text_color(if open {
                    Theme::accent()
                } else {
                    Theme::text_dim()
                })
                .hover(|st| st.text_color(Theme::text()).bg(Theme::row_hover()))
                .app_tooltip(move |_window, cx| crate::app::tooltip_view(tip.to_string(), cx))
                .child(tr("graph.result_view.toolbar_button"))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _: &MouseDownEvent, _, cx| this.toggle_graph_panel(cx)),
                )
                .into_any_element(),
        )
    }

    /// Dock the graph beside `grid` when it is open; follows the active
    /// result tab and refreshes when the result changes.
    pub(crate) fn wrap_with_graph_panel(
        &self,
        grid: AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(panel) = self.graph_panel.as_ref() else {
            return grid;
        };
        let slot = self.active_tab_index();
        if let Some(rs) = self.result_set_at(slot) {
            let sig = signature(
                slot,
                &rs.columns,
                &rs.rows,
                self.query_sql().unwrap_or_default(),
            ) ^ self.mask_revision;
            if sig != panel.view.read(cx).source_signature()
                && let Some(source) = self.graph_source(slot)
            {
                let view = panel.view.clone();
                cx.defer(move |cx| view.update(cx, |v, cx| v.reload(source, cx)));
            }
        }
        div()
            .flex()
            .flex_row()
            .size_full()
            .child(div().flex_1().min_w_0().min_h_0().child(grid))
            .child(
                div()
                    .flex_1()
                    .min_w(px(Theme::scaled(280.0)))
                    .h_full()
                    .border_l_1()
                    .border_color(Theme::border())
                    .child(panel.view.clone()),
            )
            .into_any_element()
    }
}

use crate::tooltip::AppTooltip as _;

#[cfg(test)]
mod tests {
    use super::*;
    use sqlly_intel::graph::{GraphEdge, GraphNode};

    fn col(n: &str) -> ResultColumn {
        ResultColumn {
            name: n.into(),
            data_type: String::new(),
            nullable: true,
        }
    }

    #[test]
    fn graph_results_are_recognised() {
        let edge_list = [col("source"), col("target")];
        assert!(looks_like_graph(
            &edge_list,
            Some(&[CellValue::I64(1), CellValue::I64(2)]),
            "SELECT source, target FROM e",
            DatabaseType::MySql
        ));
        let plain = [col("name"), col("total")];
        assert!(!looks_like_graph(
            &plain,
            Some(&[CellValue::String("a".into()), CellValue::I64(2)]),
            "SELECT name, total FROM t",
            DatabaseType::Postgres
        ));
        let pgq = [col("a_id"), col("b_id")];
        assert!(looks_like_graph(
            &pgq,
            None,
            "SELECT * FROM GRAPH_TABLE (g MATCH (a IS Person)-[e IS Knows]->(b IS Person) COLUMNS (a.id AS a_id, b.id AS b_id))",
            DatabaseType::Postgres
        ));
        let age = [col("p")];
        assert!(looks_like_graph(
            &age,
            Some(&[CellValue::String(
                r#"{"id": 1, "label": "Person", "properties": {}}::vertex"#.into()
            )]),
            "SELECT * FROM cypher('g', $$ MATCH (p) RETURN p $$) AS (p agtype)",
            DatabaseType::Postgres
        ));
        // SQL Server: two columns both called `name`, read through MATCH.
        let mssql = [col("name"), col("name")];
        let row = [
            CellValue::String("Alice".into()),
            CellValue::String("Bob".into()),
        ];
        assert!(looks_like_graph(
            &mssql,
            Some(&row),
            "SELECT p1.name, p2.name FROM Person p1, friendOf f, Person p2 WHERE MATCH(p1-(f)->p2)",
            DatabaseType::SqlServer
        ));
        assert!(!looks_like_graph(
            &mssql,
            Some(&row),
            "SELECT a.name, b.name FROM Person a JOIN Person b ON b.boss = a.id",
            DatabaseType::SqlServer
        ));
    }

    #[test]
    fn signature_tracks_reruns_and_tabs() {
        let cols = vec![col("source"), col("target")];
        let rows = vec![vec![CellValue::I64(1), CellValue::I64(2)]];
        let a = signature(0, &cols, &rows, "q");
        assert_eq!(a, signature(0, &cols, &rows, "q"));
        assert_ne!(a, signature(1, &cols, &rows, "q"));
        assert_ne!(a, signature(0, &cols, &rows, "q2"));
        let rows2 = vec![vec![CellValue::I64(1), CellValue::I64(3)]];
        assert_ne!(a, signature(0, &cols, &rows2, "q"));
    }

    #[gpui::test]
    fn a_graph_leaves_the_values_of_masked_columns_out(cx: &mut gpui::TestAppContext) {
        use sqlly_services::QueryEvent;
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        let (view, cx) = cx.add_window_view(|_window, cx| ResultsView::new(cx));
        view.update(cx, |view, cx| {
            let columns = vec![col("source"), col("target"), col("label")];
            view.handle_event(QueryEvent::ResultSet { index: 0, columns }, cx);
            let text = |value: &str| CellValue::String(value.into());
            let rows = vec![vec![text("a"), text("b"), text("SECRETNAME")]];
            view.handle_event(QueryEvent::Rows { index: 0, rows }, cx);
            view.handle_event(QueryEvent::Completed { elapsed_ms: 1 }, cx);
            let before = view.graph_source(0).expect("a source");
            assert!(format!("{:?}", before.rows).contains("SECRETNAME"));
            view.mask_column_here("label", cx);
            let after = view.graph_source(0).expect("a source");
            assert!(!format!("{:?}", after.rows).contains("SECRETNAME"));
            assert_ne!(
                before.signature(),
                after.signature(),
                "an open graph reloads"
            );
        });
    }

    /// The panel compares the full result's signature with the capped copy
    /// it was built from; a result past the cap must not read as changed,
    /// or every render reloads the graph and resets its layout.
    #[test]
    fn signature_of_a_capped_source_matches_the_full_result() {
        let cols = vec![col("source"), col("target")];
        let full: Vec<Vec<CellValue>> = (0..MAX_ROWS as i64 + 50)
            .map(|i| vec![CellValue::I64(i), CellValue::I64(i + 1)])
            .collect();
        let capped: Vec<Vec<CellValue>> = full.iter().take(MAX_ROWS + 1).cloned().collect();
        assert_eq!(
            signature(0, &cols, &full, "q"),
            signature(0, &cols, &capped, "q")
        );
    }

    #[test]
    fn capping_keeps_a_consistent_graph() {
        let mut g = GraphResult::default();
        for i in 0..5 {
            g.upsert_node(GraphNode {
                id: format!("n:{i}"),
                labels: vec![],
                properties: Default::default(),
                rows: vec![i],
            });
        }
        for i in 0..4 {
            g.upsert_edge(GraphEdge {
                id: format!("e:{i}"),
                label: None,
                source: format!("n:{i}"),
                target: format!("n:{}", i + 1),
                properties: Default::default(),
                rows: vec![i],
            });
        }
        assert_eq!(cap_nodes(&mut g, 10), 0);
        assert_eq!(cap_nodes(&mut g, 3), 2);
        assert_eq!(g.nodes.len(), 3);
        assert_eq!(g.edges.len(), 2);
        assert!(g.node("n:2").is_some() && g.node("n:4").is_none());
    }

    #[test]
    fn every_blocker_and_choice_has_text() {
        for b in [
            ExpandBlocker::NoGraphModel,
            ExpandBlocker::NoKey,
            ExpandBlocker::UnknownVertexTable("t".into()),
        ] {
            assert!(!blocker_text(&b).is_empty());
        }
        for d in [
            ExpandDirection::Both,
            ExpandDirection::Outgoing,
            ExpandDirection::Incoming,
        ] {
            assert!(!tr(direction_key(d)).is_empty());
        }
        assert!(!size_by_label(None).is_empty());
        assert!(!size_by_label(Some(SIZE_BY_DEGREE)).is_empty());
        assert_eq!(size_by_label(Some("age")), "age");
    }
}

#[cfg(test)]
#[path = "masked_tests.rs"]
mod masked_tests;
