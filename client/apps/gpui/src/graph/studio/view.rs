//! [`StudioView`]: the Graph Database Studio window's state and data flow.
//!
//! Every database request goes the same way: build a [`StudioQuery`],
//! compile it for the connected target, show the exact statements in the
//! Generated SQL tab, pass each through the read-only gate, run it with a
//! cancel handle, map the rows back to graph elements and hand them to the
//! [`Scene`] with the request's ticket. A ticket that was cancelled,
//! superseded or belongs to another database is dropped on arrival, and a
//! failed request leaves the scene as it was (G10, G11, G19).

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use gpui::{
    AppContext as _, Bounds, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Pixels,
    Point, Subscription, Window,
};
use gpui_component::input::{InputEvent, InputState};
use gpui_component::menu::PopupMenu;
use gpui_component::select::{SelectEvent, SelectState};
use serde_json::Value;
use sqlly_datatable::SqllyDataTable;
use sqlly_intel::graph::studio::compile::{CompiledQuery, apply_mapping, compile};
use sqlly_intel::graph::studio::identity::{NodeIdentity, SourceScope};
use sqlly_intel::graph::studio::ir::{
    DEFAULT_SEARCH_LIMIT, Direction, ExpandSpec, FetchSpec, Limits, PathSpec, SearchSpec,
    StudioQuery,
};
use sqlly_intel::graph::studio::layout::{
    LayoutEdge, LayoutKind, LayoutNode, LayoutParams, layout,
};
use sqlly_intel::graph::studio::perspective::Perspective;
use sqlly_intel::graph::studio::scene::{
    ExpansionId, ExpansionKind, GraphDelta, RequestTicket, Scene, SceneStatus,
};
use sqlly_intel::graph::studio::schema::{StudioSchema, TypeId};
use sqlly_intel::graph::studio::target::{StudioCapabilities, StudioTarget};

use super::backend::{self, ExportFormat, ExportScope, Opened, ProbeOutcome, Suggestion};
use super::model::{
    Camera, Instant, NODE_RADIUS, Purpose, Requests, WorldRect, ease, layout_seed, lerp,
    spawn_position,
};
use crate::app::StatusLevel;
use crate::localization;
use crate::tool_dialog::{
    CANCELLED_MESSAGE, QueryCancel, ToolDialogContext, ToolQueryOutcome, ToolQuerySet,
};

/// Rows fetched for a type sample from the explorer.
const SAMPLE_ROWS: u32 = 25;
/// Rows a statement may return when the compiler set no probe limit.
const DEFAULT_ROW_CAP: usize = 5_000;
/// Layout animation length.
const ANIMATION: Duration = Duration::from_millis(420);
const FRAME: Duration = Duration::from_millis(16);
/// Default hop limit for "find path".
const DEFAULT_PATH_HOPS: u32 = 6;
/// Suggestions shown under the search bar.
const SUGGESTION_LIMIT: usize = 8;

/// What the host does for the Studio.
#[derive(Clone)]
pub enum StudioEvent {
    /// Open SQL in a new editor tab bound to the Studio's connection and
    /// database (never executed by the host).
    OpenSql {
        sql: String,
        profile: Box<sqlly_core::ConnectionProfile>,
    },
}

impl EventEmitter<StudioEvent> for StudioView {}

/// Which graph the Studio shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StudioMode {
    /// Tables as nodes, foreign keys as relationships (every SQL engine).
    Relational,
    /// The server's own graph (node/edge tables, property graphs, labels).
    Native,
    /// Native and relational types together.
    Hybrid,
}

impl StudioMode {
    pub const ALL: [StudioMode; 3] = [
        StudioMode::Relational,
        StudioMode::Native,
        StudioMode::Hybrid,
    ];
}

pub const LAYOUTS: [LayoutKind; 5] = [
    LayoutKind::Force,
    LayoutKind::Hierarchical,
    LayoutKind::Radial,
    LayoutKind::Circular,
    LayoutKind::Grid,
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadState {
    Loading,
    Ready,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CountState {
    Loading,
    Done(u64),
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BottomTab {
    Sql,
    Parameters,
    Results,
    Activity,
}

impl BottomTab {
    pub const ALL: [BottomTab; 4] = [
        BottomTab::Sql,
        BottomTab::Parameters,
        BottomTab::Results,
        BottomTab::Activity,
    ];
}

/// What the inspector shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inspected {
    Node(String),
    Edge(String),
}

/// What a double-click on a node does (spec §4: configurable).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoubleClick {
    Expand,
    Inspect,
}

/// A press on the canvas, tracked by window-level listeners so releasing
/// outside the canvas (or the window) still ends it (G30).
#[derive(Debug, Clone, PartialEq)]
pub enum CanvasDrag {
    None,
    Pan {
        start: (f32, f32),
        pan0: (f32, f32),
        moved: bool,
    },
    Nodes {
        start: (f32, f32),
        ids: Vec<String>,
        origin: Vec<(f32, f32)>,
        moved: bool,
    },
    Band {
        start: (f32, f32),
        current: (f32, f32),
        additive: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Panel {
    Left,
    Right,
    Bottom,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PanelDrag {
    pub panel: Panel,
    pub start: f32,
    pub size0: f32,
}

struct Animation {
    from: BTreeMap<String, (f32, f32)>,
    to: BTreeMap<String, (f32, f32)>,
    started: Instant,
}

/// Results for one statement chain, accumulated until the last one lands.
struct Chain {
    ticket: RequestTicket,
    statements: Vec<CompiledQuery>,
    next: usize,
    delta: GraphDelta,
}

pub struct StudioView {
    pub(super) context: ToolDialogContext,
    pub(super) database: String,
    pub(super) target: StudioTarget,
    pub(super) probe_state: LoadState,
    pub(super) probe_version: Option<String>,
    pub(super) relational: Option<StudioSchema>,
    pub(super) native: Option<StudioSchema>,
    pub(super) schema: StudioSchema,
    pub(super) schema_state: LoadState,
    pub(super) mode: StudioMode,
    pub(super) mode_select: Entity<SelectState<Vec<String>>>,
    /// The mode changed without the picker (schema load); the next render
    /// moves the picker to it.
    pub(super) mode_select_stale: bool,
    pub(super) perspective: Perspective,
    pub(super) scene: Scene,
    pub(super) camera: Camera,
    /// Live drawn positions, world units, by canonical node id.
    pub(super) positions: BTreeMap<String, (f32, f32)>,
    animation: Option<Animation>,
    animation_generation: u64,
    pub(super) layout_kind: LayoutKind,
    pub(super) layout_select: Entity<SelectState<Vec<String>>>,
    layout_generation: u64,
    /// Fit the camera once the next layout lands (first results).
    fit_pending: bool,
    pub(super) requests: Requests<QueryCancel>,
    pub(super) timings: BTreeMap<ExpansionId, Duration>,
    pub(super) compiled: Vec<CompiledQuery>,
    pub(super) compile_error: Option<String>,
    pub(super) results: Option<ToolQuerySet>,
    pub(super) results_grid: Option<Entity<SqllyDataTable>>,
    pub(super) params_grid: Option<Entity<SqllyDataTable>>,
    pub(super) notice: Option<(StatusLevel, String)>,
    pub(super) type_counts: BTreeMap<TypeId, CountState>,
    pub(super) hidden_types: BTreeSet<TypeId>,
    pub(super) hidden_edge_types: BTreeSet<TypeId>,
    /// Neighbour counts per edge type for a node (on demand, §8).
    pub(super) neighbour_counts: BTreeMap<String, Result<Vec<(TypeId, u64)>, String>>,
    /// Full property values fetched for the inspector (wide values).
    pub(super) fetched: BTreeMap<String, Result<serde_json::Map<String, Value>, String>>,
    pub(super) aux_loading: BTreeSet<String>,
    pub(super) inspected: Option<Inspected>,
    pub(super) selected_edges: BTreeSet<String>,
    /// Keyboard cursor (G31).
    pub(super) focus_node: Option<String>,
    pub(super) hovered: Option<(Inspected, (f32, f32))>,
    pub(super) highlight: Option<(BTreeSet<String>, BTreeSet<String>)>,
    pub(super) dim_unrelated: bool,
    pub(super) show_legend: bool,
    pub(super) show_edge_labels: bool,
    pub(super) double_click: DoubleClick,
    pub(super) drag: CanvasDrag,
    pub(super) panel_drag: Option<PanelDrag>,
    pub(super) left_w: f32,
    pub(super) right_w: f32,
    pub(super) bottom_h: f32,
    pub(super) left_collapsed: bool,
    pub(super) right_collapsed: bool,
    pub(super) bottom_collapsed: bool,
    pub(super) bottom_tab: BottomTab,
    pub(super) table_view: bool,
    pub(super) scene_grid: Option<Entity<SqllyDataTable>>,
    pub(super) scene_grid_rows: Vec<String>,
    pub(super) search_input: Entity<InputState>,
    pub(super) search_text: String,
    pub(super) suggestions: Vec<Suggestion>,
    pub(super) suggestion_ix: usize,
    pub(super) suggestions_open: bool,
    pub(super) menu: Option<(Entity<PopupMenu>, Point<Pixels>)>,
    pub(super) menu_dismiss: Option<Subscription>,
    pub(super) canvas_bounds: Cell<Option<Bounds<Pixels>>>,
    /// A search to run once the schema is loaded (table context menu).
    seed: Option<(String, String)>,
    /// The search now running reads the whole table (no usable index):
    /// said again with its result so the warning isn't lost.
    broad_scan_pending: bool,
    pub(super) focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

/// "1 node", "3 relationships": a worded count for the notice and legend.
/// `kind` is `nodes` or `edges`.
pub(super) fn count_label(kind: &str, count: usize) -> String {
    let key = match (kind, count == 1) {
        ("nodes", true) => "graph.studio.canvas.count_nodes_one",
        ("nodes", false) => "graph.studio.canvas.count_nodes_other",
        (_, true) => "graph.studio.canvas.count_edges_one",
        (_, false) => "graph.studio.canvas.count_edges_other",
    };
    localization::format(key, &[("count", count.to_string())])
}

/// Run a backend future off the UI thread and hand its value back to the
/// view (same execution shape as `tool_dialog::run_query`).
fn spawn_backend<T: Send + 'static>(
    cx: &mut Context<StudioView>,
    fut: impl std::future::Future<Output = T> + Send + 'static,
    done: impl FnOnce(&mut StudioView, T, &mut Context<StudioView>) + 'static,
) {
    let task = cx.background_spawn(async move {
        #[cfg(not(target_arch = "wasm32"))]
        {
            Some(crate::tokio_handle().block_on(fut))
        }
        #[cfg(target_arch = "wasm32")]
        {
            crate::tokio_handle().spawn(fut).await.ok()
        }
    });
    cx.spawn(async move |this, cx| {
        if let Some(value) = task.await {
            this.update(cx, |this, cx| done(this, value, cx)).ok();
        }
    })
    .detach();
}

pub(super) fn mode_label(mode: StudioMode) -> String {
    localization::text(match mode {
        StudioMode::Relational => "graph.studio.mode.relational",
        StudioMode::Native => "graph.studio.mode.native",
        StudioMode::Hybrid => "graph.studio.mode.hybrid",
    })
}

pub(super) fn layout_label(kind: LayoutKind) -> String {
    localization::text(match kind {
        LayoutKind::Force => "graph.studio.layout.force",
        LayoutKind::Hierarchical => "graph.studio.layout.hierarchical",
        LayoutKind::Radial => "graph.studio.layout.radial",
        LayoutKind::Circular => "graph.studio.layout.circular",
        LayoutKind::Grid => "graph.studio.layout.grid",
    })
}

impl StudioView {
    pub fn new(
        context: ToolDialogContext,
        database: String,
        seed: Option<(String, String)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let db = context.profile.database_type;
        let scope = SourceScope::new(context.profile.id.0.to_string(), database.clone());
        let search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "graph.studio.search.placeholder",
            ))
        });
        let mode_select = cx.new(|cx| {
            SelectState::new(
                localization::select_labels(window, cx, || {
                    StudioMode::ALL.iter().map(|m| mode_label(*m)).collect()
                }),
                Some(gpui_component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        let layout_select = cx.new(|cx| {
            SelectState::new(
                localization::select_labels(window, cx, || {
                    LAYOUTS.iter().map(|k| layout_label(*k)).collect()
                }),
                Some(gpui_component::IndexPath::new(0)),
                window,
                cx,
            )
        });
        let search_sub = cx.subscribe_in(
            &search_input,
            window,
            |this: &mut Self, input, event: &InputEvent, window, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    if this.search_text != text {
                        this.search_text = text;
                        this.refresh_suggestions();
                        cx.notify();
                    }
                }
                InputEvent::PressEnter { .. } => {
                    if this.suggestions_open && !this.suggestions.is_empty() {
                        this.accept_suggestion(window, cx);
                    } else {
                        this.run_search(cx);
                    }
                }
                _ => {}
            },
        );
        let mode_sub = cx.subscribe_in(
            &mode_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if let Some(ix) = select.read(cx).selected_index(cx)
                    && let Some(mode) = StudioMode::ALL.get(ix.row)
                {
                    this.set_mode(*mode, cx);
                }
            },
        );
        let layout_sub = cx.subscribe_in(
            &layout_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if let Some(ix) = select.read(cx).selected_index(cx)
                    && let Some(kind) = LAYOUTS.get(ix.row)
                {
                    this.layout_kind = *kind;
                    this.relayout(true, cx);
                }
            },
        );
        let mut this = Self {
            target: StudioTarget::new(db, StudioCapabilities::default()),
            probe_state: LoadState::Loading,
            probe_version: None,
            relational: None,
            native: None,
            schema: StudioSchema::default(),
            schema_state: LoadState::Loading,
            mode: StudioMode::Relational,
            mode_select,
            mode_select_stale: false,
            perspective: Perspective::default(),
            scene: Scene::new(scope),
            camera: Camera::default(),
            positions: BTreeMap::new(),
            animation: None,
            animation_generation: 0,
            layout_kind: LayoutKind::Force,
            layout_select,
            layout_generation: 0,
            fit_pending: true,
            requests: Requests::default(),
            timings: BTreeMap::new(),
            compiled: Vec::new(),
            compile_error: None,
            results: None,
            results_grid: None,
            params_grid: None,
            notice: None,
            type_counts: BTreeMap::new(),
            hidden_types: BTreeSet::new(),
            hidden_edge_types: BTreeSet::new(),
            neighbour_counts: BTreeMap::new(),
            fetched: BTreeMap::new(),
            aux_loading: BTreeSet::new(),
            inspected: None,
            selected_edges: BTreeSet::new(),
            focus_node: None,
            hovered: None,
            highlight: None,
            dim_unrelated: false,
            show_legend: true,
            show_edge_labels: true,
            double_click: DoubleClick::Expand,
            drag: CanvasDrag::None,
            panel_drag: None,
            left_w: 240.0,
            right_w: 300.0,
            bottom_h: 220.0,
            left_collapsed: false,
            right_collapsed: false,
            bottom_collapsed: false,
            bottom_tab: BottomTab::Sql,
            table_view: false,
            scene_grid: None,
            scene_grid_rows: Vec::new(),
            search_input,
            search_text: String::new(),
            suggestions: Vec::new(),
            suggestion_ix: 0,
            suggestions_open: false,
            menu: None,
            menu_dismiss: None,
            canvas_bounds: Cell::new(None),
            seed,
            broad_scan_pending: false,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![search_sub, mode_sub, layout_sub],
            context,
            database,
        };
        this.start_probe(cx);
        this
    }

    pub(super) fn db(&self) -> sqlly_lang::sqlmodel::DatabaseType {
        self.context.profile.database_type
    }

    pub(super) fn set_notice(&mut self, level: StatusLevel, message: String) {
        self.notice = Some((level, message));
    }

    // ---- probe and schema ---------------------------------------------

    /// Probe the server's graph capabilities, then load the schema the
    /// probe allows: relational always (SQL engines), native only when the
    /// probe found native graph support.
    fn start_probe(&mut self, cx: &mut Context<Self>) {
        self.probe_state = LoadState::Loading;
        self.schema_state = LoadState::Loading;
        let services = self.context.services.clone();
        let profile = self.context.profile.clone();
        spawn_backend(
            cx,
            async move { backend::probe(&services, &profile).await },
            |this, outcome: ProbeOutcome, cx| {
                this.probe_version = outcome.target.server_version.clone();
                this.target = outcome.target;
                this.probe_state = match outcome.error {
                    Some(e) if this.target.caps.native.is_empty() => LoadState::Failed(e),
                    _ => LoadState::Ready,
                };
                this.load_schema(cx);
                cx.notify();
            },
        );
    }

    pub(super) fn native_available(&self) -> bool {
        !self.target.caps.native.is_empty()
    }

    pub(super) fn load_schema(&mut self, cx: &mut Context<Self>) {
        self.schema_state = LoadState::Loading;
        let services = self.context.services.clone();
        let profile = self.context.profile.clone();
        let database = self.database.clone();
        let target = self.target.clone();
        let want_native = self.native_available();
        spawn_backend(
            cx,
            async move {
                let relational =
                    backend::load_relational_schema(&services, &profile, &database).await;
                let native = if want_native {
                    backend::load_native_schema(&services, &profile, &target).await
                } else {
                    Ok(None)
                };
                (relational, native)
            },
            |this, (relational, native), cx| {
                let mut errors = Vec::new();
                match relational {
                    Ok(s) => this.relational = Some(s),
                    Err(e) => errors.push(e),
                }
                match native {
                    Ok(s) => this.native = s,
                    Err(e) => errors.push(e),
                }
                if this.relational.is_none() && this.native.is_none() {
                    this.schema_state = LoadState::Failed(errors.join("\n"));
                } else {
                    this.schema_state = LoadState::Ready;
                    // Native mode first when the server has a graph.
                    let mode = if this.native.is_some() {
                        StudioMode::Native
                    } else {
                        StudioMode::Relational
                    };
                    this.apply_mode(mode);
                    this.mode_select_stale = true;
                    this.run_seed(cx);
                }
                cx.notify();
            },
        );
    }

    fn apply_mode(&mut self, mode: StudioMode) {
        self.mode = mode;
        self.schema = match mode {
            StudioMode::Relational => self.relational.clone().unwrap_or_default(),
            StudioMode::Native => self.native.clone().unwrap_or_default(),
            StudioMode::Hybrid => {
                let mut s = self.native.clone().unwrap_or_default();
                if let Some(r) = self.relational.clone() {
                    s.merge(r);
                }
                s
            }
        };
        // Distinct colours for the types on screen; slots already given
        // keep their colour.
        let types: Vec<TypeId> = self
            .schema
            .node_types
            .iter()
            .map(|t| t.id.clone())
            .collect();
        self.perspective.assign_palette(types.iter());
        self.type_counts.clear();
    }

    pub(super) fn mode_available(&self, mode: StudioMode) -> bool {
        match mode {
            StudioMode::Relational => self.relational.is_some(),
            StudioMode::Native => self.native.is_some(),
            StudioMode::Hybrid => self.native.is_some() && self.relational.is_some(),
        }
    }

    fn set_mode(&mut self, mode: StudioMode, cx: &mut Context<Self>) {
        if !self.mode_available(mode) {
            let reason = if self.native_available() {
                localization::text("graph.studio.mode.native_not_loaded")
            } else {
                localization::text("graph.studio.mode.native_unsupported")
            };
            self.set_notice(StatusLevel::Info, reason);
            cx.notify();
            return;
        }
        self.apply_mode(mode);
        cx.notify();
    }

    fn run_seed(&mut self, cx: &mut Context<Self>) {
        let Some((schema, table)) = self.seed.take() else {
            return;
        };
        let qualified = if schema.is_empty() {
            table.clone()
        } else {
            format!("{schema}.{table}")
        };
        let Some(node_type) = self
            .schema
            .find_node_type(&qualified)
            .or_else(|| self.schema.find_node_type(&table))
        else {
            return;
        };
        let id = node_type.id.clone();
        self.sample_type(id, cx);
    }

    // ---- search ---------------------------------------------------------

    pub(super) fn refresh_suggestions(&mut self) {
        self.suggestions =
            backend::search_suggestions(&self.search_text, &self.schema, SUGGESTION_LIMIT);
        self.suggestion_ix = 0;
        self.suggestions_open = !self.suggestions.is_empty();
    }

    pub(super) fn accept_suggestion(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(s) = self.suggestions.get(self.suggestion_ix).cloned() else {
            return;
        };
        self.search_text = s.replacement.clone();
        self.suggestions_open = false;
        // `search_text` already matches, so the input's change echo is a
        // no-op.
        self.search_input
            .update(cx, |state, cx| state.set_value(s.replacement, window, cx));
        // Offer what comes next (`where`, then a property).
        self.refresh_suggestions();
        cx.notify();
    }

    pub(super) fn run_search(&mut self, cx: &mut Context<Self>) {
        self.suggestions_open = false;
        match backend::parse_search(&self.search_text, &self.schema) {
            Ok(search) => {
                let description = localization::format(
                    "graph.studio.activity.search",
                    &[("text", self.search_text.trim())],
                );
                self.run(
                    ExpansionKind::Search,
                    Purpose::Search,
                    description,
                    StudioQuery::Search(search.spec),
                    Vec::new(),
                    cx,
                );
                // Said after the run starts so the run's own notice
                // reset does not hide it, and again with the result.
                self.broad_scan_pending = search.broad_scan;
                if search.broad_scan {
                    self.set_notice(
                        StatusLevel::Warning,
                        localization::text("graph.studio.notice.broad_scan"),
                    );
                }
            }
            Err(e) => {
                self.set_notice(
                    StatusLevel::Info,
                    localization::format("graph.studio.search.error", &[("error", &e)]),
                );
                cx.notify();
            }
        }
    }

    /// A bounded sample of one node type (explorer click, table menu).
    pub(super) fn sample_type(&mut self, type_id: TypeId, cx: &mut Context<Self>) {
        let name = self
            .schema
            .node_type(&type_id)
            .map(|t| t.name.clone())
            .unwrap_or_else(|| type_id.to_string());
        let spec = SearchSpec {
            node_type: type_id,
            key: None,
            filter: None,
            limits: Limits {
                rows: SAMPLE_ROWS.min(DEFAULT_SEARCH_LIMIT.max(SAMPLE_ROWS)),
                ..Limits::default()
            },
        };
        let description =
            localization::format("graph.studio.activity.sample", &[("type_name", &name)]);
        self.run(
            ExpansionKind::Search,
            Purpose::Sample,
            description,
            StudioQuery::Search(spec),
            Vec::new(),
            cx,
        );
    }

    // ---- expansion, paths ------------------------------------------------

    pub(super) fn expand(
        &mut self,
        ids: Vec<String>,
        direction: Direction,
        edge_types: Vec<TypeId>,
        cx: &mut Context<Self>,
    ) {
        let from: Vec<NodeIdentity> = ids
            .iter()
            .filter_map(|k| self.scene.node(k).map(|n| n.id.clone()))
            .collect();
        if from.is_empty() {
            return;
        }
        let first = self
            .scene
            .node(&ids[0])
            .map(|n| n.caption.clone())
            .unwrap_or_default();
        let description = match direction {
            Direction::Outgoing => {
                localization::format("graph.studio.activity.expand_out", &[("node", &first)])
            }
            Direction::Incoming => {
                localization::format("graph.studio.activity.expand_in", &[("node", &first)])
            }
            Direction::Both => {
                localization::format("graph.studio.activity.expand_all", &[("node", &first)])
            }
        };
        let spec = ExpandSpec {
            from: from.clone(),
            direction,
            edge_types: edge_types
                .into_iter()
                .filter(|t| self.perspective.allows_edge(t))
                .collect(),
            target_types: Vec::new(),
            filter: None,
            limits: Limits::default(),
        };
        self.run(
            ExpansionKind::Expand,
            Purpose::Expand,
            description,
            StudioQuery::Expand(spec),
            from,
            cx,
        );
    }

    pub(super) fn find_path(&mut self, from: String, to: String, cx: &mut Context<Self>) {
        let (Some(a), Some(b)) = (self.scene.node(&from), self.scene.node(&to)) else {
            return;
        };
        // Two nodes of one type with a relationship type from that type to
        // itself (airport → airport): follow it outgoing, which SQL Server
        // and SQL/PGQ answer natively (SHORTEST_PATH, ANY SHORTEST). Any
        // direction over every type needs a recursive walk that grows
        // quickly with depth.
        let along = (a.type_id == b.type_id)
            .then(|| {
                let own: Vec<_> = self
                    .schema
                    .edge_types
                    .iter()
                    .filter(|e| e.kind.is_native() && e.connects(&a.type_id, &a.type_id))
                    .collect();
                match own.as_slice() {
                    [only] => Some((only.id.clone(), only.short_label())),
                    _ => None,
                }
            })
            .flatten();
        let description = match &along {
            Some((_, relationship)) => localization::format(
                "graph.studio.activity.path_along",
                &[
                    ("from", a.caption.as_str()),
                    ("to", b.caption.as_str()),
                    ("relationship", relationship.as_str()),
                ],
            ),
            None => localization::format(
                "graph.studio.activity.path",
                &[("from", a.caption.as_str()), ("to", b.caption.as_str())],
            ),
        };
        let (edge_types, direction) = match along {
            Some((id, _)) => (vec![id], Direction::Outgoing),
            None => (Vec::new(), Direction::Both),
        };
        let spec = PathSpec {
            from: a.id.clone(),
            to: b.id.clone(),
            edge_types,
            direction,
            min_hops: 1,
            max_hops: DEFAULT_PATH_HOPS,
            shortest: true,
            limits: Limits {
                rows: 1,
                ..Limits::default()
            },
        };
        let from_ids = vec![a.id.clone(), b.id.clone()];
        self.run(
            ExpansionKind::Path,
            Purpose::Path,
            description,
            StudioQuery::Path(spec),
            from_ids,
            cx,
        );
    }

    // ---- the request pipeline -------------------------------------------

    fn show_compiled(&mut self, statements: &[CompiledQuery], cx: &mut Context<Self>) {
        self.compiled = statements.to_vec();
        self.compile_error = None;
        let set = params_set(statements);
        self.params_grid = crate::tool_dialog::build_result_grid(&set, cx);
    }

    /// Compile and run one scene request.
    fn run(
        &mut self,
        kind: ExpansionKind,
        purpose: Purpose,
        description: String,
        query: StudioQuery,
        from: Vec<NodeIdentity>,
        cx: &mut Context<Self>,
    ) {
        let ticket = self.scene.begin(kind, description, from);
        match compile(&query, &self.schema, &self.target) {
            Err(e) => {
                let text = e.to_string();
                self.compiled.clear();
                self.params_grid = None;
                self.compile_error = Some(text.clone());
                self.scene.fail(&ticket, text.clone());
                self.bottom_tab = BottomTab::Sql;
                self.bottom_collapsed = false;
                self.set_notice(
                    StatusLevel::Error,
                    localization::format("graph.studio.notice.compile_failed", &[("error", &text)]),
                );
            }
            Ok(statements) if statements.is_empty() => {
                self.scene.apply(&ticket, GraphDelta::default(), false).ok();
            }
            Ok(statements) => {
                self.show_compiled(&statements, cx);
                for q in &statements {
                    self.scene.record_sql(&ticket, q.sql.clone());
                }
                self.requests.insert(ticket.clone(), purpose);
                self.notice = None;
                self.arm_timeout(ticket.clone(), cx);
                self.run_chain(
                    Chain {
                        ticket,
                        statements,
                        next: 0,
                        delta: GraphDelta::default(),
                    },
                    cx,
                );
            }
        }
        cx.notify();
    }

    fn run_chain(&mut self, chain: Chain, cx: &mut Context<Self>) {
        let Some(statement) = chain.statements.get(chain.next) else {
            return;
        };
        if let Err(reason) = super::model::gate_statement(self.db(), &statement.sql, false) {
            self.requests.finish(&chain.ticket);
            let message =
                localization::format("graph.studio.notice.refused", &[("reason", &reason)]);
            self.scene.fail(&chain.ticket, message.clone());
            self.set_notice(StatusLevel::Error, message);
            return;
        }
        let cap = statement
            .probe_limit
            .map(|l| l as usize + 1)
            .unwrap_or(DEFAULT_ROW_CAP);
        let sql = statement.sql.clone();
        let expansion = chain.ticket.expansion;
        let handle = crate::tool_dialog::run_query_cancellable(
            &self.context,
            sql,
            cap,
            cx,
            move |this: &mut Self, outcome, cx| {
                this.on_statement_done(chain, outcome, cx);
                cx.notify();
            },
        );
        self.requests.set_cancel(expansion, handle);
    }

    fn on_statement_done(
        &mut self,
        mut chain: Chain,
        outcome: ToolQueryOutcome,
        cx: &mut Context<Self>,
    ) {
        // Cancelled, superseded or rescoped: drop without touching anything.
        if !self.requests.is_live(&chain.ticket) {
            return;
        }
        if let Some(error) = outcome.error {
            let flight = self.requests.finish(&chain.ticket);
            if let Some(f) = flight {
                self.timings
                    .insert(chain.ticket.expansion, f.started.elapsed());
            }
            if error == CANCELLED_MESSAGE {
                self.scene.cancel(&chain.ticket);
                self.set_notice(
                    StatusLevel::Info,
                    localization::text("graph.studio.notice.cancelled"),
                );
            } else {
                // The scene is kept as it was (G19).
                self.scene.fail(&chain.ticket, error.clone());
                self.set_notice(
                    StatusLevel::Error,
                    localization::format("graph.studio.notice.query_failed", &[("error", &error)]),
                );
            }
            return;
        }
        let statement = &chain.statements[chain.next];
        let set = outcome.sets.into_iter().next().unwrap_or_default();
        let columns: Vec<String> = set.columns.iter().map(|c| c.name.clone()).collect();
        let rows: Vec<Vec<Value>> = set
            .rows
            .iter()
            .map(|r| {
                r.iter()
                    .map(sqlly_intel::graph::result::cell_to_value)
                    .collect()
            })
            .collect();
        let mut delta = apply_mapping(&statement.mapping, &self.scene.scope, &columns, &rows);
        if let Some(limit) = statement.probe_limit
            && rows.len() > limit as usize
        {
            delta.truncated = true;
        }
        chain.delta.merge(delta);
        self.results_grid = crate::tool_dialog::build_result_grid(&set, cx);
        self.results = Some(set);
        chain.next += 1;
        if chain.next < chain.statements.len() {
            self.run_chain(chain, cx);
            return;
        }
        let Some(flight) = self.requests.finish(&chain.ticket) else {
            return;
        };
        self.timings
            .insert(chain.ticket.expansion, flight.started.elapsed());
        self.apply_result(chain.ticket, flight.purpose, chain.delta, cx);
    }

    fn apply_result(
        &mut self,
        ticket: RequestTicket,
        purpose: Purpose,
        delta: GraphDelta,
        cx: &mut Context<Self>,
    ) {
        let truncated = delta.truncated;
        let unresolved = delta.unresolved_endpoints.len();
        let path = delta.paths.first().cloned();
        let anchor_ids: Vec<String> = self
            .scene
            .expansion(ticket.expansion)
            .map(|e| e.from.iter().map(|n| n.canonical()).collect())
            .unwrap_or_default();
        let root = matches!(purpose, Purpose::Search | Purpose::Sample);
        let report = match self.scene.apply(&ticket, delta, root) {
            Ok(r) => r,
            // Stale at the scene level too (a rescope raced the result).
            Err(_) => return,
        };
        if truncated && purpose == Purpose::Expand {
            for id in &anchor_ids {
                if self.scene.node(id).is_some_and(|n| n.omitted.is_empty()) {
                    self.scene.set_omitted(id, "", 0);
                }
            }
        }
        let no_path = path.is_none() && purpose == Purpose::Path;
        if let Some(path) = path {
            // Path queries return keys only: fetch the rows of the nodes
            // that arrived bare so they get their captions.
            let bare: Vec<NodeIdentity> = path
                .nodes
                .iter()
                .filter(|n| {
                    self.scene
                        .node(&n.canonical())
                        .is_some_and(|s| s.properties.is_empty())
                })
                .cloned()
                .collect();
            self.hydrate(bare, cx);
            self.highlight = Some((
                path.nodes.iter().map(|n| n.canonical()).collect(),
                path.edges.iter().map(|e| e.canonical()).collect(),
            ));
        }
        self.place_new_nodes(&anchor_ids);
        let mut parts = Vec::new();
        if no_path {
            // Nothing within the hop limit; never claimed as "no path" in
            // the database (G21).
            parts.push(localization::format(
                "graph.studio.notice.no_path",
                &[("hops", DEFAULT_PATH_HOPS)],
            ));
        } else if report.added_nodes + report.merged_nodes == 0 && purpose != Purpose::Path {
            parts.push(localization::text("graph.studio.notice.no_results"));
        } else {
            parts.push(localization::format(
                "graph.studio.notice.added",
                &[
                    ("nodes", count_label("nodes", report.added_nodes)),
                    ("edges", count_label("edges", report.added_edges)),
                ],
            ));
        }
        if truncated || report.dropped_nodes > 0 || report.dropped_edges > 0 {
            parts.push(localization::text("graph.studio.notice.partial"));
        }
        if purpose == Purpose::Search && std::mem::take(&mut self.broad_scan_pending) {
            parts.push(localization::text("graph.studio.notice.broad_scan"));
        }
        if unresolved > 0 {
            parts.push(localization::format(
                "graph.studio.notice.unresolved",
                &[("count", unresolved)],
            ));
        }
        if report.soft_warning {
            parts.push(localization::format(
                "graph.studio.notice.soft_limit",
                &[
                    ("nodes", self.scene.node_count()),
                    ("edges", self.scene.edge_count()),
                ],
            ));
        }
        let level = if truncated || report.soft_warning {
            StatusLevel::Warning
        } else {
            StatusLevel::Info
        };
        self.set_notice(level, parts.join(" "));
        self.scene_changed(cx);
        self.relayout(false, cx);
    }

    /// Cancel one request (Esc, the Activity tab, the canvas chip).
    pub(super) fn cancel_request(&mut self, expansion: ExpansionId, cx: &mut Context<Self>) {
        if let Some(flight) = self.requests.cancel(expansion) {
            if let Some(handle) = &flight.cancel {
                handle.cancel(cx);
            }
            self.timings.insert(expansion, flight.started.elapsed());
            self.scene.cancel(&flight.ticket);
            self.set_notice(
                StatusLevel::Info,
                localization::text("graph.studio.notice.cancel_requested"),
            );
            cx.notify();
        }
    }

    /// Cancel a request still running after the timeout (spec: 30 s).
    /// The query service has no statement timeout of its own for panels.
    fn arm_timeout(&mut self, ticket: RequestTicket, cx: &mut Context<Self>) {
        let secs = Limits::default().timeout_secs;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_secs(u64::from(secs)))
                .await;
            this.update(cx, |v, cx| {
                if v.requests.is_live(&ticket) {
                    v.cancel_request(ticket.expansion, cx);
                    v.set_notice(
                        StatusLevel::Error,
                        localization::format(
                            "graph.studio.notice.timed_out",
                            &[("seconds", secs.to_string())],
                        ),
                    );
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn cancel_all(&mut self, cx: &mut Context<Self>) -> bool {
        let ids = self.requests.ids();
        for id in &ids {
            self.cancel_request(*id, cx);
        }
        !ids.is_empty()
    }

    /// Fetch the rows of `nodes` and fill them in on the canvas (captions
    /// and properties), without a new expansion. Failures leave the key
    /// captions in place.
    fn hydrate(&mut self, nodes: Vec<NodeIdentity>, cx: &mut Context<Self>) {
        if nodes.is_empty() {
            return;
        }
        let query = StudioQuery::Fetch(FetchSpec { nodes, wide: false });
        let Ok(statements) = compile(&query, &self.schema, &self.target) else {
            return;
        };
        for statement in statements {
            if super::model::gate_statement(self.db(), &statement.sql, false).is_err() {
                continue;
            }
            let scope = self.scene.scope.clone();
            crate::tool_dialog::run_query_with_cap(
                &self.context,
                statement.sql.clone(),
                DEFAULT_ROW_CAP,
                cx,
                move |this: &mut Self, outcome, cx| {
                    if this.scene.scope != scope || outcome.error.is_some() {
                        return;
                    }
                    let set = outcome.sets.into_iter().next().unwrap_or_default();
                    let columns: Vec<String> = set.columns.iter().map(|c| c.name.clone()).collect();
                    let rows: Vec<Vec<Value>> = set
                        .rows
                        .iter()
                        .map(|r| {
                            r.iter()
                                .map(sqlly_intel::graph::result::cell_to_value)
                                .collect()
                        })
                        .collect();
                    let delta = apply_mapping(&statement.mapping, &scope, &columns, &rows);
                    if this.scene.hydrate(delta.nodes) > 0 {
                        this.scene_changed(cx);
                    }
                },
            );
        }
    }

    // ---- inspector data ---------------------------------------------------

    /// Fetch a node's full row including wide values (inspector).
    pub(super) fn fetch_full(&mut self, node: String, cx: &mut Context<Self>) {
        let Some(n) = self.scene.node(&node) else {
            return;
        };
        let query = StudioQuery::Fetch(FetchSpec {
            nodes: vec![n.id.clone()],
            wide: true,
        });
        self.run_aux(node, query, AuxKind::Fetch, cx);
    }

    /// Neighbour counts per relationship type for one node (on demand).
    pub(super) fn count_neighbours(&mut self, node: String, cx: &mut Context<Self>) {
        let Some(n) = self.scene.node(&node) else {
            return;
        };
        let query = StudioQuery::CountNeighbors {
            node: n.id.clone(),
            direction: Direction::Both,
        };
        self.run_aux(node, query, AuxKind::Count, cx);
    }

    fn run_aux(&mut self, node: String, query: StudioQuery, kind: AuxKind, cx: &mut Context<Self>) {
        let statements = match compile(&query, &self.schema, &self.target) {
            Ok(s) => s,
            Err(e) => {
                let text = e.to_string();
                self.compile_error = Some(text.clone());
                self.compiled.clear();
                self.store_aux(&node, kind, Err(text));
                cx.notify();
                return;
            }
        };
        let Some(statement) = statements.into_iter().next() else {
            return;
        };
        self.show_compiled(std::slice::from_ref(&statement), cx);
        if let Err(reason) = super::model::gate_statement(self.db(), &statement.sql, false) {
            self.store_aux(&node, kind, Err(reason));
            cx.notify();
            return;
        }
        let scope = self.scene.scope.clone();
        self.aux_loading.insert(node.clone());
        crate::tool_dialog::run_query_with_cap(
            &self.context,
            statement.sql.clone(),
            DEFAULT_ROW_CAP,
            cx,
            move |this: &mut Self, outcome, cx| {
                this.aux_loading.remove(&node);
                // Another database by now: the answer is not for this scene.
                if this.scene.scope != scope {
                    return;
                }
                let result = match outcome.error {
                    Some(e) => Err(e),
                    None => {
                        let set = outcome.sets.into_iter().next().unwrap_or_default();
                        let columns: Vec<String> =
                            set.columns.iter().map(|c| c.name.clone()).collect();
                        let rows: Vec<Vec<Value>> = set
                            .rows
                            .iter()
                            .map(|r| {
                                r.iter()
                                    .map(sqlly_intel::graph::result::cell_to_value)
                                    .collect()
                            })
                            .collect();
                        Ok(apply_mapping(&statement.mapping, &scope, &columns, &rows))
                    }
                };
                this.store_aux(&node, kind, result);
                cx.notify();
            },
        );
        cx.notify();
    }

    fn store_aux(&mut self, node: &str, kind: AuxKind, result: Result<GraphDelta, String>) {
        match kind {
            AuxKind::Fetch => {
                let value = result.map(|d| {
                    d.nodes
                        .into_iter()
                        .find(|n| n.id.canonical() == node)
                        .map(|n| n.properties)
                        .unwrap_or_default()
                });
                self.fetched.insert(node.to_string(), value);
            }
            AuxKind::Count => {
                let value = result.map(|d| d.counts);
                if let Ok(counts) = &value {
                    // Known totals turn the "+ more" badge into a number.
                    let loaded = self.loaded_per_edge_type(node);
                    for (edge_type, total) in counts {
                        let have = loaded.get(edge_type).copied().unwrap_or(0);
                        if *total > have {
                            self.scene
                                .set_omitted(node, edge_type.as_str(), total - have);
                        }
                    }
                }
                self.neighbour_counts.insert(node.to_string(), value);
            }
        }
    }

    pub(super) fn loaded_per_edge_type(&self, node: &str) -> BTreeMap<TypeId, u64> {
        let mut out = BTreeMap::new();
        for e in self.scene.incident_edges(node) {
            *out.entry(e.type_id.clone()).or_insert(0) += 1;
        }
        out
    }

    /// Row count of one node type (explorer, on demand).
    pub(super) fn count_type(&mut self, type_id: TypeId, cx: &mut Context<Self>) {
        let Some(node_type) = self.schema.node_type(&type_id) else {
            return;
        };
        let Some(sql) = backend::type_count_sql(self.db(), node_type) else {
            self.type_counts.insert(
                type_id,
                CountState::Failed(localization::text(
                    "graph.studio.explorer.count_unavailable",
                )),
            );
            cx.notify();
            return;
        };
        if let Err(reason) = super::model::gate_statement(self.db(), &sql, false) {
            self.type_counts.insert(type_id, CountState::Failed(reason));
            cx.notify();
            return;
        }
        self.type_counts
            .insert(type_id.clone(), CountState::Loading);
        let scope = self.scene.scope.clone();
        crate::tool_dialog::run_query_with_cap(
            &self.context,
            sql,
            1,
            cx,
            move |this: &mut Self, outcome, cx| {
                if this.scene.scope != scope {
                    return;
                }
                let state = match outcome.error {
                    Some(e) => CountState::Failed(e),
                    None => outcome
                        .sets
                        .first()
                        .and_then(|s| s.rows.first())
                        .and_then(|r| r.first())
                        .and_then(|c| match c {
                            sqlly_core::CellValue::I64(n) => u64::try_from(*n).ok(),
                            sqlly_core::CellValue::String(s) => s.trim().parse().ok(),
                            sqlly_core::CellValue::F64(f) => Some(*f as u64),
                            _ => None,
                        })
                        .map(CountState::Done)
                        .unwrap_or_else(|| CountState::Failed(String::new())),
                };
                this.type_counts.insert(type_id, state);
                cx.notify();
            },
        );
        cx.notify();
    }

    // ---- scene actions ---------------------------------------------------

    /// Selected node ids in scene order.
    pub(super) fn selected_nodes(&self) -> Vec<String> {
        self.scene
            .nodes()
            .map(|n| n.id.canonical())
            .filter(|k| self.scene.selection.contains(k))
            .collect()
    }

    pub(super) fn select_only(&mut self, id: Option<String>) {
        self.scene.selection.clear();
        self.selected_edges.clear();
        if let Some(id) = id {
            self.scene.selection.insert(id.clone());
            self.inspected = Some(Inspected::Node(id.clone()));
            self.focus_node = Some(id);
        }
    }

    pub(super) fn remove_nodes(&mut self, ids: Vec<String>, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        self.scene.remove(&ids);
        self.scene_changed(cx);
    }

    pub(super) fn set_hidden(&mut self, ids: Vec<String>, hidden: bool, cx: &mut Context<Self>) {
        if ids.is_empty() {
            return;
        }
        self.scene.set_hidden(&ids, hidden);
        for id in &ids {
            self.scene.selection.remove(id);
            self.selected_edges.remove(id);
        }
        self.scene_changed(cx);
    }

    pub(super) fn set_pinned(&mut self, ids: Vec<String>, pinned: bool, cx: &mut Context<Self>) {
        let at: Vec<(String, (f32, f32))> = ids
            .iter()
            .filter_map(|k| self.positions.get(k).map(|p| (k.clone(), *p)))
            .collect();
        self.scene.set_positions(&at, false);
        self.scene.set_pinned(&ids, pinned);
        self.scene_changed(cx);
    }

    pub(super) fn collapse(&mut self, expansion: ExpansionId, cx: &mut Context<Self>) {
        if let Ok(removed) = self.scene.collapse(expansion) {
            self.set_notice(
                StatusLevel::Info,
                localization::format("graph.studio.notice.collapsed", &[("count", removed)]),
            );
            self.scene_changed(cx);
        }
    }

    pub(super) fn set_type_hidden(
        &mut self,
        type_id: TypeId,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        if hidden {
            self.hidden_types.insert(type_id.clone());
        } else {
            self.hidden_types.remove(&type_id);
        }
        self.scene.set_type_hidden(&type_id, hidden);
        self.scene_changed(cx);
    }

    pub(super) fn set_edge_type_hidden(
        &mut self,
        type_id: TypeId,
        hidden: bool,
        cx: &mut Context<Self>,
    ) {
        if hidden {
            self.hidden_edge_types.insert(type_id.clone());
        } else {
            self.hidden_edge_types.remove(&type_id);
        }
        self.scene.set_type_hidden(&type_id, hidden);
        self.scene_changed(cx);
    }

    /// Show only this relationship type.
    pub(super) fn isolate_edge_type(&mut self, type_id: TypeId, cx: &mut Context<Self>) {
        let others: BTreeSet<TypeId> = self
            .scene
            .edges()
            .map(|e| e.type_id.clone())
            .filter(|t| t != &type_id)
            .collect();
        let ids: Vec<String> = self
            .scene
            .edges()
            .filter(|e| others.contains(&e.type_id))
            .map(|e| e.id.canonical())
            .collect();
        self.hidden_edge_types = others;
        self.hidden_edge_types.remove(&type_id);
        self.scene.set_hidden(&ids, true);
        self.scene_changed(cx);
    }

    pub(super) fn show_everything(&mut self, cx: &mut Context<Self>) {
        self.hidden_types.clear();
        self.hidden_edge_types.clear();
        self.highlight = None;
        self.scene.show_all();
        self.scene_changed(cx);
    }

    pub(super) fn clear_scene(&mut self, cx: &mut Context<Self>) {
        // Nothing in flight may land on the cleared canvas.
        for flight in self.requests.drain() {
            if let Some(handle) = &flight.cancel {
                handle.cancel(cx);
            }
            self.scene.cancel(&flight.ticket);
        }
        self.scene.clear();
        self.positions.clear();
        self.highlight = None;
        self.inspected = None;
        self.focus_node = None;
        self.selected_edges.clear();
        self.fit_pending = true;
        self.scene_changed(cx);
    }

    pub(super) fn undo(&mut self, cx: &mut Context<Self>) {
        if self.scene.undo().is_some() {
            self.sync_positions_from_scene();
            self.scene_changed(cx);
        }
    }

    pub(super) fn redo(&mut self, cx: &mut Context<Self>) {
        if self.scene.redo().is_some() {
            self.sync_positions_from_scene();
            self.scene_changed(cx);
        }
    }

    fn sync_positions_from_scene(&mut self) {
        let live: BTreeSet<String> = self.scene.nodes().map(|n| n.id.canonical()).collect();
        self.positions.retain(|k, _| live.contains(k));
        let stored: Vec<(String, (f32, f32))> = self
            .scene
            .nodes()
            .filter_map(|n| n.position.map(|p| (n.id.canonical(), p)))
            .collect();
        for (k, p) in stored {
            self.positions.insert(k, p);
        }
        self.place_new_nodes(&[]);
    }

    /// Give nodes without a position a spot next to the node they were
    /// reached from, so the canvas grows from there (spec §4).
    fn place_new_nodes(&mut self, anchors: &[String]) {
        let anchor = anchors.iter().find_map(|a| self.positions.get(a).copied());
        let fresh: Vec<String> = self
            .scene
            .nodes()
            .map(|n| n.id.canonical())
            .filter(|k| !self.positions.contains_key(k))
            .collect();
        let count = fresh.len();
        for (i, k) in fresh.into_iter().enumerate() {
            let stored = self.scene.node(&k).and_then(|n| n.position);
            let p = stored.unwrap_or_else(|| spawn_position(anchor, i, count));
            self.positions.insert(k, p);
        }
    }

    /// Bookkeeping after anything changed what is on the canvas.
    pub(super) fn scene_changed(&mut self, cx: &mut Context<Self>) {
        // Nodes move or go away: a hover tooltip would point at nothing.
        self.hovered = None;
        let live: BTreeSet<String> = self.scene.nodes().map(|n| n.id.canonical()).collect();
        self.positions.retain(|k, _| live.contains(k));
        self.selected_edges.retain(|k| self.scene.edge(k).is_some());
        if let Some(Inspected::Node(k)) = &self.inspected
            && !live.contains(k)
        {
            self.inspected = None;
        }
        if let Some(Inspected::Edge(k)) = &self.inspected
            && self.scene.edge(k).is_none()
        {
            self.inspected = None;
        }
        if self.focus_node.as_ref().is_some_and(|k| !live.contains(k)) {
            self.focus_node = None;
        }
        if self.table_view {
            self.rebuild_scene_grid(cx);
        }
        cx.notify();
    }

    // ---- layout ------------------------------------------------------------

    /// Lay the visible scene out off the UI thread, then animate toward the
    /// result in small steps. `full` re-places every unpinned node (layout
    /// picker); otherwise existing positions are kept (expansion).
    pub(super) fn relayout(&mut self, full: bool, cx: &mut Context<Self>) {
        let nodes: Vec<_> = self.scene.visible_nodes().collect();
        if nodes.is_empty() {
            return;
        }
        let index: BTreeMap<String, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.canonical(), i))
            .collect();
        let layout_nodes: Vec<LayoutNode> = nodes
            .iter()
            .map(|n| {
                let id = n.id.canonical();
                let keep = !full || n.pinned;
                LayoutNode {
                    position: keep.then(|| self.positions.get(&id).copied()).flatten(),
                    pinned: n.pinned,
                    radius: NODE_RADIUS,
                    id,
                }
            })
            .collect();
        let edges: Vec<LayoutEdge> = self
            .scene
            .visible_edges()
            .filter_map(|e| {
                Some(LayoutEdge {
                    source: *index.get(&e.id.source().canonical())?,
                    target: *index.get(&e.id.target().canonical())?,
                    weight: 1.0,
                })
            })
            .collect();
        let roots: Vec<usize> = nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.root)
            .map(|(i, _)| i)
            .collect();
        let params = LayoutParams {
            kind: self.layout_kind,
            seed: layout_seed(std::env::var("SQLLY_GRAPH_LAYOUT_SEED").ok().as_deref()),
            roots,
            ..LayoutParams::default()
        };
        self.layout_generation += 1;
        let generation = self.layout_generation;
        let ids: Vec<String> = layout_nodes.iter().map(|n| n.id.clone()).collect();
        let task = cx.background_spawn(async move { layout(&layout_nodes, &edges, &params) });
        cx.spawn(async move |this, cx| {
            let positions = task.await;
            this.update(cx, |this, cx| {
                if this.layout_generation != generation {
                    return;
                }
                let to: BTreeMap<String, (f32, f32)> = ids
                    .into_iter()
                    .zip(positions)
                    .filter(|(_, p)| p.0.is_finite() && p.1.is_finite())
                    .collect();
                this.animate_to(to, cx);
            })
            .ok();
        })
        .detach();
    }

    fn animate_to(&mut self, to: BTreeMap<String, (f32, f32)>, cx: &mut Context<Self>) {
        // Nodes being dragged stay under the pointer.
        let dragging: BTreeSet<String> = match &self.drag {
            CanvasDrag::Nodes {
                ids, moved: true, ..
            } => ids.iter().cloned().collect(),
            _ => BTreeSet::new(),
        };
        let to: BTreeMap<String, (f32, f32)> = to
            .into_iter()
            .filter(|(k, _)| !dragging.contains(k))
            .collect();
        let from: BTreeMap<String, (f32, f32)> = to
            .keys()
            .map(|k| (k.clone(), self.positions.get(k).copied().unwrap_or(to[k])))
            .collect();
        self.animation = Some(Animation {
            from,
            to,
            started: Instant::now(),
        });
        self.animation_generation += 1;
        let generation = self.animation_generation;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(FRAME).await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        if this.animation_generation != generation {
                            return false;
                        }
                        this.step_animation(cx)
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    /// One animation frame; false once settled.
    fn step_animation(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(anim) = &self.animation else {
            return false;
        };
        let t = anim.started.elapsed().as_secs_f32() / ANIMATION.as_secs_f32();
        let k = ease(t);
        for (id, to) in &anim.to {
            let from = anim.from.get(id).copied().unwrap_or(*to);
            if self.scene.node(id).is_some() {
                self.positions.insert(id.clone(), lerp(from, *to, k));
            }
        }
        cx.notify();
        if t < 1.0 {
            return true;
        }
        let settled: Vec<(String, (f32, f32))> = anim
            .to
            .iter()
            .filter(|(k, _)| self.scene.node(k).is_some())
            .map(|(k, p)| (k.clone(), *p))
            .collect();
        self.animation = None;
        self.scene.set_positions(&settled, false);
        if self.fit_pending {
            self.fit_pending = false;
            self.fit_all();
        }
        false
    }

    // ---- camera ----------------------------------------------------------

    pub(super) fn view_size(&self) -> (f32, f32) {
        match self.canvas_bounds.get() {
            Some(b) => (f32::from(b.size.width), f32::from(b.size.height)),
            None => (800.0, 500.0),
        }
    }

    pub(super) fn fit_ids(&mut self, ids: &[String]) {
        let rect = WorldRect::around(
            ids.iter().filter_map(|k| self.positions.get(k).copied()),
            NODE_RADIUS * 2.0,
        );
        if let Some(rect) = rect {
            self.camera = Camera::fit(rect, self.view_size(), 32.0);
        }
    }

    pub(super) fn fit_all(&mut self) {
        let ids: Vec<String> = self
            .scene
            .visible_nodes()
            .map(|n| n.id.canonical())
            .collect();
        self.fit_ids(&ids);
    }

    pub(super) fn fit_selection(&mut self) {
        let ids = self.selected_nodes();
        if ids.is_empty() {
            self.fit_all();
        } else {
            self.fit_ids(&ids);
        }
    }

    // ---- clipboard, tabs, files -------------------------------------------

    pub(super) fn copy_text(&mut self, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.set_notice(
            StatusLevel::Success,
            localization::text("graph.studio.notice.copied"),
        );
        cx.notify();
    }

    pub(super) fn generated_sql(&self) -> String {
        self.compiled
            .iter()
            .map(|q| q.sql.trim_end().to_string())
            .collect::<Vec<_>>()
            .join(";\n\n")
    }

    pub(super) fn open_sql_in_tab(&mut self, sql: String, cx: &mut Context<Self>) {
        if sql.trim().is_empty() {
            self.set_notice(
                StatusLevel::Info,
                localization::text("graph.studio.notice.no_sql"),
            );
            cx.notify();
            return;
        }
        let mut profile = self.context.profile.clone();
        profile.database = Some(self.database.clone());
        cx.emit(StudioEvent::OpenSql {
            sql,
            profile: Box::new(profile),
        });
        self.set_notice(
            StatusLevel::Success,
            localization::text("graph.studio.notice.opened_tab"),
        );
        cx.notify();
    }

    /// Compile a fetch for one node and open it in a query tab, where the
    /// row can be read and edited through the normal grid.
    pub(super) fn open_row_in_tab(&mut self, node: String, cx: &mut Context<Self>) {
        let Some(n) = self.scene.node(&node) else {
            return;
        };
        let query = StudioQuery::Fetch(FetchSpec {
            nodes: vec![n.id.clone()],
            wide: true,
        });
        match compile(&query, &self.schema, &self.target) {
            Ok(statements) => {
                self.show_compiled(&statements, cx);
                let sql = self.generated_sql();
                self.open_sql_in_tab(sql, cx);
            }
            Err(e) => {
                let text = e.to_string();
                self.compile_error = Some(text.clone());
                self.compiled.clear();
                self.set_notice(
                    StatusLevel::Error,
                    localization::format("graph.studio.notice.compile_failed", &[("error", &text)]),
                );
                cx.notify();
            }
        }
    }

    pub(super) fn export(
        &mut self,
        format: ExportFormat,
        scope: ExportScope,
        cx: &mut Context<Self>,
    ) {
        backend::store_positions(&mut self.scene, &self.positions);
        let svg = super::paint::svg_options(Some(self.database.clone()));
        let text = backend::export_scene(
            &self.scene,
            &self.schema,
            &self.perspective,
            format,
            scope,
            &svg,
        );
        let filename = format!("{}.{}", format.file_stem(), format.extension());
        self.save_text(text, filename, cx);
    }

    pub(super) fn save_project(&mut self, cx: &mut Context<Self>) {
        backend::store_positions(&mut self.scene, &self.positions);
        let camera = (self.camera.pan.0, self.camera.pan.1, self.camera.zoom);
        let text = backend::save_project(&self.scene, &self.context.profile, camera);
        self.save_text(text, "graph.sqllygraph".to_string(), cx);
    }

    fn save_text(&mut self, text: String, filename: String, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let rx = cx.prompt_for_new_path(std::path::Path::new("."), Some(&filename));
            cx.spawn(async move |this, cx| {
                let Ok(Ok(Some(path))) = rx.await else {
                    return;
                };
                let result = std::fs::write(&path, text.as_bytes());
                this.update(cx, |this, cx| {
                    match result {
                        Ok(()) => this.set_notice(
                            StatusLevel::Success,
                            localization::format(
                                "graph.studio.notice.saved",
                                &[("path", path.display().to_string())],
                            ),
                        ),
                        Err(e) => this.set_notice(
                            StatusLevel::Error,
                            localization::format(
                                "graph.studio.notice.write_failed",
                                &[("error", e.to_string())],
                            ),
                        ),
                    }
                    cx.notify();
                })
                .ok();
            })
            .detach();
        }
        // No file system in the browser build: the text goes to the
        // clipboard instead.
        #[cfg(target_arch = "wasm32")]
        {
            let _ = filename;
            self.copy_text(text, cx);
        }
    }

    pub(super) fn open_project(&mut self, cx: &mut Context<Self>) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let rx = cx.prompt_for_paths(gpui::PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: None,
            });
            cx.spawn(async move |this, cx| {
                let Ok(Ok(Some(paths))) = rx.await else {
                    return;
                };
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                let text = std::fs::read_to_string(&path).map_err(|e| e.to_string());
                this.update(cx, |this, cx| this.load_project_text(text, cx))
                    .ok();
            })
            .detach();
        }
        #[cfg(target_arch = "wasm32")]
        {
            let _ = cx;
        }
    }

    pub(super) fn load_project_text(
        &mut self,
        text: Result<String, String>,
        cx: &mut Context<Self>,
    ) {
        let opened = match text {
            Ok(t) => backend::open_project(&t, &mut self.scene, &self.schema),
            Err(e) => Opened::Failed(e),
        };
        match opened {
            Opened::Failed(e) => self.set_notice(
                StatusLevel::Error,
                localization::format("graph.studio.notice.open_failed", &[("error", &e)]),
            ),
            // Identities are only meaningful in their own database (G11).
            Opened::OtherDatabase(database) => self.set_notice(
                StatusLevel::Warning,
                localization::format(
                    "graph.studio.notice.other_database",
                    &[("database", &database)],
                ),
            ),
            Opened::Restored {
                nodes,
                lost,
                camera,
            } => {
                // Types the schema no longer has are flagged, not dropped (G23).
                let missing: Vec<String> = self
                    .scene
                    .nodes()
                    .filter(|n| self.schema.node_type(&n.type_id).is_none())
                    .map(|n| n.id.canonical())
                    .collect();
                self.scene.mark_missing(&missing);
                self.sync_positions_from_scene();
                self.camera = Camera {
                    pan: (camera.0, camera.1),
                    zoom: super::model::clamp_zoom(camera.2),
                };
                self.set_notice(
                    StatusLevel::Info,
                    localization::format(
                        "graph.studio.notice.project_opened",
                        &[("nodes", nodes), ("missing", lost.max(missing.len()))],
                    ),
                );
            }
        }
        self.scene_changed(cx);
    }

    // ---- table view ----------------------------------------------------------

    pub(super) fn rebuild_scene_grid(&mut self, cx: &mut Context<Self>) {
        let (set, ids) = scene_table(&self.scene, &self.schema);
        self.scene_grid_rows = ids;
        self.scene_grid = crate::tool_dialog::build_result_grid(&set, cx);
    }

    /// The node behind the table view's selected row.
    pub(super) fn scene_grid_selection(&self, cx: &gpui::App) -> Option<String> {
        let grid = self.scene_grid.as_ref()?;
        let row = crate::tool_dialog::selected_source_row(grid, cx)?;
        self.scene_grid_rows.get(row).cloned()
    }

    pub(super) fn latest_status(&self) -> Option<(SceneStatus, Option<String>, bool)> {
        self.scene
            .expansions()
            .last()
            .map(|e| (e.status, e.error.clone(), e.truncated))
    }

    pub(super) fn native_unavailable_reason(&self) -> Option<String> {
        if self.native_available() {
            return None;
        }
        Some(match &self.probe_state {
            LoadState::Loading => localization::text("graph.studio.explorer.probing"),
            LoadState::Failed(e) => {
                localization::format("graph.studio.explorer.probe_failed", &[("error", e)])
            }
            LoadState::Ready => localization::text("graph.studio.explorer.native_none"),
        })
    }
}

#[derive(Debug, Clone, Copy)]
enum AuxKind {
    Fetch,
    Count,
}

fn text_column(name: &str) -> sqlly_core::ResultColumn {
    sqlly_core::ResultColumn {
        name: name.to_string(),
        data_type: "text".to_string(),
        nullable: true,
    }
}

/// The Parameters tab: one row per parameter of every statement.
pub(super) fn params_set(statements: &[CompiledQuery]) -> ToolQuerySet {
    use sqlly_core::CellValue;
    ToolQuerySet {
        columns: vec![
            text_column(&localization::text("graph.studio.parameters.column_name")),
            text_column(&localization::text("graph.studio.parameters.column_value")),
            text_column(&localization::text("graph.studio.parameters.column_type")),
            text_column(&localization::text(
                "graph.studio.parameters.column_statement",
            )),
        ],
        rows: statements
            .iter()
            .enumerate()
            .flat_map(|(i, q)| {
                q.params.iter().map(move |p| {
                    vec![
                        CellValue::String(p.name.clone()),
                        CellValue::String(match &p.value {
                            Value::String(s) => s.clone(),
                            other => other.to_string(),
                        }),
                        CellValue::String(p.sql_type.clone()),
                        CellValue::I64(i as i64 + 1),
                    ]
                })
            })
            .collect(),
    }
}

/// The scene as rows for the table view (G31): one per visible node, with
/// its type, caption, key, relationship count and state.
pub(super) fn scene_table(scene: &Scene, schema: &StudioSchema) -> (ToolQuerySet, Vec<String>) {
    use sqlly_core::CellValue;
    let mut ids = Vec::new();
    let rows = scene
        .visible_nodes()
        .map(|n| {
            let id = n.id.canonical();
            let type_name = schema
                .node_type(&n.type_id)
                .map(|t| t.name.clone())
                .unwrap_or_else(|| n.type_id.to_string());
            let key: Vec<String> =
                n.id.key
                    .iter()
                    .map(sqlly_intel::graph::studio::identity::KeyValue::display)
                    .collect();
            let degree = scene.incident_edges(&id).len() as i64;
            let mut state = Vec::new();
            if n.pinned {
                state.push(localization::text("graph.studio.table.state_pinned"));
            }
            if n.missing {
                state.push(localization::text("graph.studio.table.state_missing"));
            }
            if !n.omitted.is_empty() {
                state.push(localization::text("graph.studio.table.state_more"));
            }
            ids.push(id);
            vec![
                CellValue::String(type_name),
                CellValue::String(n.caption.clone()),
                CellValue::String(key.join(", ")),
                CellValue::I64(degree),
                CellValue::String(state.join(" ")),
            ]
        })
        .collect();
    (
        ToolQuerySet {
            columns: vec![
                text_column(&localization::text("graph.studio.table.column_type")),
                text_column(&localization::text("graph.studio.table.column_caption")),
                text_column(&localization::text("graph.studio.table.column_key")),
                text_column(&localization::text(
                    "graph.studio.table.column_relationships",
                )),
                text_column(&localization::text("graph.studio.table.column_state")),
            ],
            rows,
        },
        ids,
    )
}
