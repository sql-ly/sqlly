use std::future::Future;
use std::sync::Arc;

use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, IntoElement, Render,
    Subscription, Task, Window, div, prelude::*, px,
};
use gpui_component::IndexPath;
use gpui_component::button::Button;
use gpui_component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType, ResultColumn};
use sqlly_datatable::{Selection, SqllyDataTable};
use sqlly_lance::ddl::CatalogReceipt;
use sqlly_lance::mutation::CommitReceipt;
use sqlly_lance::{
    CancellationToken, DistanceMetric, IndexList, SchemaMetadata, SearchExecution, SearchMode,
    SearchRequest, VersionList,
};
use sqlly_retrieval::{
    DatasetRef, ExecutionMode, FilterSpec, FilterStage, ModelRef, SearchConfig, SearchIntent,
    SearchRun, VectorMetric,
};

use crate::cell_detail_model::{CellEditGate, DockSide, FocusedCell};
use crate::cell_detail_panel::{CellDetailEvent, CellDetailPanel};
use crate::lance::theme::Theme;
use crate::tool_dialog::selected_source_row;

use super::backend::{
    BackendError, BackendResult, LanceBackend, OverviewData, PageRows, SearchRows, TableRows,
};
use super::detective::{RetrievalDetectiveView, VectorQueryTemplate};
use super::index_lab::{IndexLabEvent, IndexLabView};
use super::lab_backend::{NativeCatalogBackend, SharedCatalogBackend};
use super::maintenance::{LanceMaintenanceView, MaintenanceEvent};
use super::management::{LanceManagementEvent, LanceManagementView, ManagementMode};
use super::management_backend::ExportReceipt;
use super::management_native::{NativeHistoryBackend, NativeTransferBackend};
use super::media_explorer::{MediaExplorerEvent, MediaExplorerView};
use super::model::{
    LanceAccessChip, LanceCheckout, LanceRefLabel, LanceSection, LanceSectionGroup,
    MAX_SEARCH_RESULTS, SectionMemory, VectorInputError,
};
use super::observatory::{ObservatoryEvent, ObservatoryView};
use super::op_host;
use super::retrieval_backend::{
    NativeRetrievalBackend, dataset_ref, default_id_column, native_backend,
    resolved_dataset_for_schema, retrieval_model, search_run_from_native, suite_for_run,
};
use super::search_lab::{LabBaseline, SearchLabDraft, SearchLabTemplate, SearchLabView};
use super::time_machine::{LanceTimeMachineEvent, LanceTimeMachineView};
use super::view_model::{
    LanceErrorKind, OperationPhase, OperationState, SchemaViewModel, SearchFormModel,
    SearchValidationError, VectorEvidence, adjacent_section, section_index,
};
use super::view_support::{field, text_column};

mod children;
mod column_summary;
mod data_page;
mod data_tools;
mod explain;
mod export_handoff;
mod grid_menu;
mod grids;
mod handoff;
mod inspector;
mod new_table;
mod operations;
mod overview;
pub(crate) mod paging;
mod question;
mod render;
mod render_search;
mod render_status;
mod result_cache;
pub mod roles;
mod root;
mod schema_diff;
mod schema_tools;
mod text;
mod workspace;
use grids::*;
use paging::DataPageState;
use roles::{RoleOverrides, SemanticRole};
use text::*;

#[derive(Debug, Clone)]
pub enum LanceTableEvent {
    OpenVersion(u64),
    /// Open a read-only tab on a tag or branch of this table.
    OpenCheckout(LanceCheckout),
    /// A table was added to this connection (a media folder or chunked
    /// import); the explorer should list it.
    TablesChanged,
    /// Open a SQLLY query tab on this connection with this DataFusion SQL.
    OpenSql(String),
    WriteOptInRequested,
    Committed(CommitReceipt),
    Exported(ExportReceipt),
    Restored(CommitReceipt),
    /// An index or table maintenance change landed (Index Autopsy rehearsal
    /// apply, or the Maintenance panel).
    CatalogCommitted(CatalogReceipt),
}

pub struct LanceTableView {
    backend: Arc<dyn LanceBackend>,
    profile: ConnectionProfile,
    table: String,
    version: Option<u64>,
    /// Set when the tab was opened by tag or branch.
    checkout: Option<LanceCheckout>,
    section: LanceSection,
    /// The section each strip group last showed.
    section_memory: SectionMemory,
    scan_operation: OperationState,
    vector_operation: OperationState,
    overview_operation: OperationState,
    page: DataPageState,
    /// Quick search, grid-menu actions, column summaries and the result cache.
    tools: data_tools::DataTools,
    /// Schema code export and schema comparison.
    schema_tools: schema_tools::SchemaTools,
    data_elapsed_ms: Option<u128>,
    /// Absolute row offsets (within the current page) whose vectors are loaded.
    loaded_vector_rows: Vec<usize>,
    vector_error: Option<BackendError>,
    filter_input: Entity<InputState>,
    order_select: Entity<SelectState<Vec<String>>>,
    page_size_select: Entity<SelectState<Vec<String>>>,
    page_selects_dirty: bool,
    overview: Option<OverviewData>,
    overview_error: Option<BackendError>,
    /// Overview lists every capability, not only the limited ones.
    show_all_capabilities: bool,
    /// Overview shows why the unavailable capabilities are unavailable.
    show_capability_reasons: bool,
    /// Overview shows every fact, not only the headline ones.
    show_overview_details: bool,
    /// The connection's Date format, read when the overview loads.
    overview_date_format: crate::preferences::DateFormat,
    role_overrides: RoleOverrides,
    role_selects: Vec<(SemanticRole, Entity<SelectState<Vec<String>>>)>,
    roles_dirty: bool,
    role_save_error: Option<String>,
    schema_operation: OperationState,
    indexes_operation: OperationState,
    versions_operation: OperationState,
    search_operation: OperationState,
    data: Option<Arc<TableRows>>,
    data_grid: Option<Entity<SqllyDataTable>>,
    data_error: Option<BackendError>,
    schema: Option<SchemaViewModel>,
    schema_metadata: Option<SchemaMetadata>,
    retrieval_backend: Option<Arc<NativeRetrievalBackend>>,
    /// The retrieval backend being opened; it keeps repeat requests from
    /// opening it twice and is dropped on shutdown.
    retrieval_backend_task: Option<Task<()>>,
    retrieval_run: Option<SearchRun>,
    query_template: Option<VectorQueryTemplate>,
    /// The Search Lab's baseline: the latest search unless pinned.
    lab_baseline: LabBaseline,
    /// `lab_baseline` revision `search_lab_view` was built from.
    search_lab_revision: u64,
    /// Set whenever Search Lab inputs (baseline, versions, version tags, or
    /// resolved tab version) changed and need to be pushed once.
    search_lab_dirty: bool,
    detective_view: Option<Entity<RetrievalDetectiveView>>,
    detective_subscription: Option<Subscription>,
    search_lab_view: Option<Entity<SearchLabView>>,
    search_lab_subscription: Option<Subscription>,
    management_view: Option<Entity<LanceManagementView>>,
    /// Browse → Export: its own Management view kept on the export panel,
    /// so exporting (a read) never shares state with the writing tools.
    export_view: Option<Entity<LanceManagementView>>,
    /// An "Export rows…" scope waiting for the Management view to exist.
    pending_export_scope: Option<sqlly_lance::transfer::ExportScope>,
    explain: explain::ExplainState,
    /// A "New Lance table" tab: only the Tables create form, no table yet.
    new_table_mode: bool,
    time_machine_view: Option<Entity<LanceTimeMachineView>>,
    /// From/To versions to preselect once Time Machine is created (`from:
    /// None` is the current version).
    pending_compare: Option<(Option<u64>, u64)>,
    index_lab_view: Option<Entity<IndexLabView>>,
    observatory_view: Option<Entity<ObservatoryView>>,
    media_view: Option<Entity<MediaExplorerView>>,
    maintenance_view: Option<Entity<LanceMaintenanceView>>,
    /// Ingestion Lab, Trace Inspector and Projects, created on first visit.
    workspace: workspace::WorkspaceViews,
    /// Sub-tab of the Indexes section: `false` is the index list, `true` the
    /// Maintenance panel.
    indexes_maintenance: bool,
    /// Palette jumps and row hand-offs waiting for their view to exist.
    handoffs: handoff::Handoffs,
    retrieval_error: Option<BackendError>,
    last_search_request: Option<SearchRequest>,
    schema_grid: Option<Entity<SqllyDataTable>>,
    schema_error: Option<BackendError>,
    indexes: Option<IndexList>,
    indexes_grid: Option<Entity<SqllyDataTable>>,
    indexes_error: Option<BackendError>,
    versions: Option<VersionList>,
    /// Main-branch tag names per version, loaded with the version list, so
    /// version pickers can say "v22 · good-release".
    version_tags: std::collections::BTreeMap<u64, Vec<String>>,
    versions_grid: Option<Entity<SqllyDataTable>>,
    versions_error: Option<BackendError>,
    selected_version: Option<u64>,
    form: SearchFormModel,
    search_result: Option<SearchRows>,
    search_grid: Option<Entity<SqllyDataTable>>,
    search_error: Option<BackendError>,
    search_validation: Option<SearchValidationError>,
    /// Full-text, hybrid and filtered-vector controls plus saved searches.
    search_playground: Option<render_search::PlaygroundSlot>,
    /// Whether this tab's Search shows its advanced settings (column,
    /// execution, metric, filter...) or only their one-line summary.
    search_options_open: bool,
    vector_input: Entity<TextareaState>,
    /// The typed-question box of the Search section.
    question: question::QuestionState,
    top_k_input: Entity<InputState>,
    nprobes_input: Entity<InputState>,
    refine_factor_input: Entity<InputState>,
    ef_input: Entity<InputState>,
    distance_min_input: Entity<InputState>,
    distance_max_input: Entity<InputState>,
    copied_code_status: Option<String>,
    vector_select: Entity<SelectState<Vec<String>>>,
    metric_select: Entity<SelectState<Vec<String>>>,
    mode_select: Entity<SelectState<Vec<String>>>,
    selects_dirty: bool,
    syncing_selects: bool,
    inspector: Entity<CellDetailPanel>,
    inspector_visible: bool,
    inspector_expanded: bool,
    inspector_side: DockSide,
    last_focus: Option<FocusedCell>,
    /// The grid section and cell whose detail the shared inspector shows,
    /// so switching grids (or reloading one) never leaves another grid's row
    /// on screen. `None` forces the next sync to repaint.
    inspector_shown: Option<(LanceSection, Option<FocusedCell>)>,
    focus_handle: FocusHandle,
    /// The section-group switch's own keyboard stop (Tab reaches it; the
    /// arrow keys and Home/End move between groups).
    group_strip_focus: FocusHandle,
    /// The strip switched groups from the keyboard: hand focus back to it
    /// once the new section's views have rendered (some take focus on
    /// their first frame).
    strip_focus_pending: bool,
    focus_pending: bool,
    closed: bool,
    #[cfg(test)]
    successful_scan_versions: Vec<u64>,
    #[cfg(test)]
    successful_search_elapsed_ms: Vec<u128>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<LanceTableEvent> for LanceTableView {}

impl Focusable for LanceTableView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl LanceTableView {
    pub fn new(
        profile: ConnectionProfile,
        table: String,
        version: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::with_backend(
            Arc::new(super::backend::NativeLanceBackend::new(profile.clone())),
            profile,
            table,
            version,
            window,
            cx,
        )
    }

    /// A read-only tab on a tag or branch. Main-branch tags read their
    /// version directly; branch reads go through a checkout of the branch.
    pub fn at_checkout(
        profile: ConnectionProfile,
        table: String,
        checkout: LanceCheckout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let backend: Arc<dyn LanceBackend> = match &checkout.branch {
            Some(branch) => {
                let reference = match checkout.version {
                    Some(version) => sqlly_lance::history::RefSelector::BranchVersion {
                        branch: branch.clone(),
                        version,
                    },
                    None => sqlly_lance::history::RefSelector::Branch(branch.clone()),
                };
                Arc::new(super::backend::NativeLanceBackend::at_reference(
                    profile.clone(),
                    table.clone(),
                    reference,
                ))
            }
            None => Arc::new(super::backend::NativeLanceBackend::new(profile.clone())),
        };
        let version = checkout.main_version();
        let mut view = Self::with_backend(backend, profile, table, version, window, cx);
        view.checkout = Some(checkout);
        view
    }

    pub fn checkout(&self) -> Option<&LanceCheckout> {
        self.checkout.as_ref()
    }

    /// Title for the workspace tab hosting this view.
    pub fn tab_title(&self) -> String {
        if self.new_table_mode {
            crate::localization::text("lance.table.new_table_tab_title")
        } else {
            text::tab_title_text(&self.table, self.checkout.as_ref())
        }
    }

    /// A branch checkout reads through its own adapter; the child panels
    /// that open their own main-branch connections are not offered there.
    pub(super) fn is_branch_checkout(&self) -> bool {
        self.checkout
            .as_ref()
            .is_some_and(LanceCheckout::is_branch_checkout)
    }

    pub fn with_backend(
        backend: Arc<dyn LanceBackend>,
        profile: ConnectionProfile,
        table: String,
        version: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut this = Self::build(backend, profile, table, version, window, cx);
        // The first page waits for the schema so vector columns can be left
        // out of it (see `apply_schema`).
        this.load_schema(cx);
        this.load_overview(cx);
        this.load_indexes(cx);
        this.load_versions(cx);
        this
    }

    /// The view without any loads started.
    fn build(
        backend: Arc<dyn LanceBackend>,
        profile: ConnectionProfile,
        table: String,
        version: Option<u64>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let vector_input = cx.new(|cx| {
            TextareaState::new(window, cx).auto_grow(3, 6).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.search.raw_vector_placeholder",
                ),
            )
        });
        let top_k_input = cx.new(|cx| InputState::new(window, cx).default_value("10"));
        let nprobes_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.auto_placeholder",
            ))
        });
        let refine_factor_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.auto_placeholder",
            ))
        });
        let ef_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.auto_placeholder",
            ))
        });
        let distance_min_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.distance_min_placeholder",
            ))
        });
        let distance_max_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.search.distance_max_placeholder",
            ))
        });
        let vector_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let metric_select = cx.new(|cx| {
            SelectState::new(
                vec!["L2".to_string(), "Cosine".to_string(), "Dot".to_string()],
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let mode_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, || {
                    vec![
                        crate::localization::text("lance.search.execution_exact"),
                        crate::localization::text("lance.search.execution_ann"),
                    ]
                }),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let inspector = cx.new(CellDetailPanel::new);
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.data.filter_placeholder",
            ))
        });
        let order_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let page_size_select = cx.new(|cx| {
            SelectState::new(
                paging::PAGE_SIZES
                    .iter()
                    .map(|size| size.to_string())
                    .collect::<Vec<_>>(),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let role_selects = SemanticRole::ALL
            .iter()
            .map(|role| {
                (
                    *role,
                    cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx)),
                )
            })
            .collect::<Vec<_>>();
        let mut subscriptions = Vec::new();
        let (question, question_subscriptions) = question::QuestionState::new(window, cx);
        subscriptions.extend(question_subscriptions);
        let (tools, tool_subscriptions) = data_tools::DataTools::new(window, cx);
        subscriptions.extend(tool_subscriptions);
        let schema_tools = schema_tools::SchemaTools::new(&table, window, cx);
        subscriptions.extend(Self::page_subscriptions(
            &filter_input,
            &order_select,
            &page_size_select,
            window,
            cx,
        ));
        for (role, select) in &role_selects {
            subscriptions.push(Self::role_subscription(*role, select, window, cx));
        }
        subscriptions.push(cx.subscribe_in(
            &vector_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    if this.form.vector_json != value {
                        this.form.vector_json = value;
                        this.invalidate_search(cx);
                    }
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &top_k_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change => {
                    let value = input.read(cx).value().to_string();
                    if this.form.top_k != value {
                        this.form.top_k = value;
                        this.invalidate_search(cx);
                    }
                }
                InputEvent::PressEnter { .. } => this.run_search_section(cx),
                _ => {}
            },
        ));
        for (input_entity, setter) in [
            (
                &nprobes_input,
                (|form: &mut SearchFormModel, v: String| form.nprobes = v)
                    as fn(&mut SearchFormModel, String),
            ),
            (&refine_factor_input, |form, v| form.refine_factor = v),
            (&ef_input, |form, v| form.ef = v),
            (&distance_min_input, |form, v| form.distance_min = v),
            (&distance_max_input, |form, v| form.distance_max = v),
        ] {
            subscriptions.push(cx.subscribe_in(
                input_entity,
                window,
                move |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change => {
                        let value = input.read(cx).value().to_string();
                        setter(&mut this.form, value);
                        this.copied_code_status = None;
                        this.invalidate_search(cx);
                    }
                    InputEvent::PressEnter { .. } => this.run_search_section(cx),
                    _ => {}
                },
            ));
        }
        subscriptions.push(cx.subscribe_in(
            &vector_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects {
                    return;
                }
                let Some(index) = select.read(cx).selected_index(cx).map(|index| index.row) else {
                    return;
                };
                let Some(column) = this
                    .form
                    .vectors
                    .get(index)
                    .map(|column| column.path.clone())
                else {
                    return;
                };
                if this.form.vector_column.as_ref() != Some(&column) {
                    this.form.vector_column = Some(column);
                    this.invalidate_search(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &metric_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects {
                    return;
                }
                let Some(metric) = select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| super::view_support::metric_at(index.row))
                else {
                    return;
                };
                if this.form.metric != metric {
                    this.form.metric = metric;
                    this.invalidate_search(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &mode_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, _window, cx| {
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                if this.syncing_selects {
                    return;
                }
                let mode = match select.read(cx).selected_index(cx).map(|index| index.row) {
                    Some(0) => SearchMode::Exact,
                    Some(1) => SearchMode::Approximate,
                    _ => return,
                };
                if this.form.mode != mode {
                    this.form.mode = mode;
                    this.invalidate_search(cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &inspector,
            window,
            |this, _panel, event: &CellDetailEvent, _window, cx| match event {
                CellDetailEvent::Close => {
                    this.inspector_visible = false;
                    this.inspector_expanded = false;
                    cx.notify();
                }
                CellDetailEvent::OpenAsDialog => {
                    this.inspector_visible = true;
                    this.inspector_expanded = true;
                    cx.notify();
                }
                CellDetailEvent::ToggleSide => {
                    this.inspector_side = match this.inspector_side {
                        DockSide::Right => DockSide::Bottom,
                        DockSide::Bottom => DockSide::Right,
                    };
                    this.inspector_expanded = false;
                    cx.notify();
                }
                CellDetailEvent::FocusColumn(column) => {
                    this.focus_inspector_column(*column, cx);
                }
                // KQL insertion and the JSON census belong to Kusto results;
                // the Lance inspector has no editor or census to feed.
                CellDetailEvent::StageEdit { .. }
                | CellDetailEvent::InsertText(_)
                | CellDetailEvent::CensusRequested { .. } => {}
            },
        ));
        let mut this = Self {
            new_table_mode: false,
            explain: explain::ExplainState::default(),
            backend,
            profile,
            table,
            version,
            checkout: None,
            section: LanceSection::Data,
            section_memory: SectionMemory::default(),
            scan_operation: OperationState::default(),
            vector_operation: OperationState::default(),
            overview_operation: OperationState::default(),
            page: DataPageState::default(),
            tools,
            schema_tools,
            data_elapsed_ms: None,
            loaded_vector_rows: Vec::new(),
            vector_error: None,
            filter_input,
            order_select,
            page_size_select,
            page_selects_dirty: true,
            overview: None,
            overview_error: None,
            show_all_capabilities: false,
            show_capability_reasons: false,
            show_overview_details: false,
            overview_date_format: crate::preferences::DateFormat::default(),
            role_overrides: RoleOverrides::default(),
            role_selects,
            roles_dirty: true,
            role_save_error: None,
            schema_operation: OperationState::default(),
            indexes_operation: OperationState::default(),
            versions_operation: OperationState::default(),
            search_operation: OperationState::default(),
            data: None,
            data_grid: None,
            data_error: None,
            schema: None,
            schema_metadata: None,
            retrieval_backend: None,
            retrieval_backend_task: None,
            retrieval_run: None,
            query_template: None,
            lab_baseline: LabBaseline::default(),
            search_lab_revision: 0,
            search_lab_dirty: true,
            detective_view: None,
            detective_subscription: None,
            search_lab_view: None,
            search_lab_subscription: None,
            management_view: None,
            export_view: None,
            pending_export_scope: None,
            time_machine_view: None,
            pending_compare: None,
            index_lab_view: None,
            observatory_view: None,
            media_view: None,
            maintenance_view: None,
            workspace: workspace::WorkspaceViews::default(),
            indexes_maintenance: false,
            handoffs: handoff::Handoffs::default(),
            retrieval_error: None,
            last_search_request: None,
            schema_grid: None,
            schema_error: None,
            indexes: None,
            indexes_grid: None,
            indexes_error: None,
            versions: None,
            version_tags: std::collections::BTreeMap::new(),
            versions_grid: None,
            versions_error: None,
            selected_version: None,
            form: SearchFormModel::default(),
            search_result: None,
            search_grid: None,
            search_error: None,
            search_validation: None,
            search_playground: None,
            search_options_open: false,
            vector_input,
            question,
            top_k_input,
            nprobes_input,
            refine_factor_input,
            ef_input,
            distance_min_input,
            distance_max_input,
            copied_code_status: None,
            vector_select,
            metric_select,
            mode_select,
            selects_dirty: true,
            syncing_selects: false,
            inspector,
            // Opens on the first cell selection, like a query result tab,
            // instead of taking a quarter of the width while empty.
            inspector_visible: false,
            inspector_expanded: false,
            inspector_side: DockSide::Right,
            last_focus: None,
            inspector_shown: None,
            focus_handle: cx.focus_handle(),
            group_strip_focus: cx.focus_handle().tab_stop(true),
            strip_focus_pending: false,
            focus_pending: true,
            closed: false,
            #[cfg(test)]
            successful_scan_versions: Vec::new(),
            #[cfg(test)]
            successful_search_elapsed_ms: Vec::new(),
            _subscriptions: subscriptions,
        };
        this.role_overrides = roles::semantic_role_overrides(this.profile.id.0, &this.table);
        let localization_sub =
            op_host::observe_localization_changed(window, cx, |this: &mut Self, _window, cx| {
                this.relocalize_grids(cx);
            });
        this._subscriptions.push(localization_sub);
        this
    }

    fn relocalize_grids(&mut self, cx: &mut Context<Self>) {
        if let Some(schema) = &self.schema {
            self.schema_grid = grids::schema_grid(schema, cx);
        }
        if let Some(indexes) = &self.indexes {
            self.indexes_grid = grids::indexes_grid(indexes, cx);
        }
        if let Some(versions) = &self.versions {
            self.versions_grid = grids::versions_grid(versions, cx);
        }
        if let Some(result) = &self.search_result {
            let menu = grid_menu::LanceGridMenu {
                view: cx.weak_entity(),
                columns: Vec::new(),
                sensitive: Vec::new(),
                vectors: Vec::new(),
                record_ids: self.grid_has_record_ids(&result.table.columns),
                source: handoff::RecordSource::Search,
            };
            self.search_grid = crate::lance::view_support::search_result_grid_with_menu(
                &result.table.columns,
                &result.table.rows,
                menu,
                cx,
            );
        }
        if let Some(diff) = &self.schema_tools.diff {
            self.schema_tools.diff_grid = (!diff.is_identical())
                .then(|| schema_tools::schema_diff_grid(diff, cx))
                .flatten();
        }
        cx.notify();
    }

    pub fn profile(&self) -> &ConnectionProfile {
        &self.profile
    }

    /// The tab's connection was edited and saved while the tab is open. When
    /// the edit changed whether the connection may write (Read-only or
    /// Select-only), the tab takes the saved profile and drops every panel
    /// built from the old one, so each is rebuilt on its next visit with the
    /// new permission and none keeps writing after Read-only was turned on.
    pub fn adopt_saved_profile(&mut self, saved: &ConnectionProfile, cx: &mut Context<Self>) {
        if saved.id != self.profile.id
            || (saved.enforce_read_only == self.profile.enforce_read_only
                && saved.block_all_but_select == self.profile.block_all_but_select
                && saved.require_approved_changes == self.profile.require_approved_changes)
        {
            return;
        }
        self.profile = saved.clone();
        self.management_view = None;
        self.export_view = None;
        self.time_machine_view = None;
        self.index_lab_view = None;
        self.observatory_view = None;
        self.media_view = None;
        self.maintenance_view = None;
        self.workspace = workspace::WorkspaceViews::default();
        self.load_overview(cx);
        cx.notify();
    }

    pub fn table(&self) -> &str {
        &self.table
    }

    pub fn requested_version(&self) -> Option<u64> {
        self.version
    }

    pub fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_pending = true;
        cx.notify();
    }

    /// Drops a focus request that has not rendered yet, so an overlay opened
    /// in the same update (the "Go to Section…" picker) keeps keyboard focus.
    pub fn cancel_focus_request(&mut self) {
        self.focus_pending = false;
    }

    pub fn cancel_active_operation(&mut self, cx: &mut Context<Self>) -> bool {
        if self.section == LanceSection::Search && self.cancel_search_playground(cx) {
            return true;
        }
        match self.section {
            LanceSection::Detective => {
                if let Some(view) = &self.detective_view {
                    return view.update(cx, |view, cx| view.cancel_all_operations(cx));
                }
            }
            LanceSection::SearchLab => {
                if let Some(view) = &self.search_lab_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::Management => {
                if let Some(view) = &self.management_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::Export => {
                return self.export_view.as_ref().is_some_and(|view| {
                    view.update(cx, |view, cx| view.cancel_active_operation(cx))
                });
            }
            LanceSection::TimeMachine => {
                if let Some(view) = &self.time_machine_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::IndexLab => {
                if let Some(view) = &self.index_lab_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::Observatory => {
                if let Some(view) = &self.observatory_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::Media => {
                if let Some(view) = &self.media_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::Indexes if self.indexes_maintenance => {
                if let Some(view) = &self.maintenance_view {
                    return view.update(cx, |view, cx| view.cancel_active_operation(cx));
                }
            }
            LanceSection::Ingestion | LanceSection::Traces | LanceSection::Projects => {
                return self.cancel_workspace_operations(true, cx);
            }
            _ => {}
        }
        let cancelled = self.operation_mut(self.section).cancel();
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn cancel_all_operations(&mut self, cx: &mut Context<Self>) -> bool {
        let mut cancelled = false;
        for operation in self.operations_mut() {
            cancelled |= operation.cancel();
        }
        if let Some(view) = &self.detective_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_all_operations(cx));
        }
        if let Some(view) = &self.search_lab_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.management_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.export_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.time_machine_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.index_lab_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.observatory_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.media_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        if let Some(view) = &self.maintenance_view {
            cancelled |= view.update(cx, |view, cx| view.cancel_active_operation(cx));
        }
        cancelled |= self.cancel_workspace_operations(false, cx);
        cancelled |= self.cancel_search_playground(cx);
        if cancelled {
            cx.notify();
        }
        cancelled
    }

    pub fn shutdown(&mut self) {
        self.closed = true;
        self.retrieval_backend_task = None;
        for operation in self.operations_mut() {
            operation.close();
        }
        self.detective_view.take();
        self.detective_subscription = None;
        self.search_lab_view.take();
        self.search_lab_subscription = None;
        self.search_playground = None;
        self.management_view.take();
        self.export_view.take();
        self.time_machine_view.take();
        self.index_lab_view.take();
        self.observatory_view.take();
        self.media_view.take();
        self.maintenance_view.take();
        self.shutdown_workspace_views();
    }

    fn operations_mut(&mut self) -> [&mut OperationState; 12] {
        [
            &mut self.question.operation,
            &mut self.question.record_operation,
            &mut self.explain.operation,
            &mut self.tools.summary_operation,
            &mut self.schema_tools.compare_operation,
            &mut self.scan_operation,
            &mut self.vector_operation,
            &mut self.overview_operation,
            &mut self.schema_operation,
            &mut self.indexes_operation,
            &mut self.versions_operation,
            &mut self.search_operation,
        ]
    }

    fn operation_mut(&mut self, section: LanceSection) -> &mut OperationState {
        match section {
            LanceSection::Data => &mut self.scan_operation,
            LanceSection::Overview => &mut self.overview_operation,
            LanceSection::Schema => &mut self.schema_operation,
            LanceSection::Indexes => &mut self.indexes_operation,
            LanceSection::Versions => &mut self.versions_operation,
            LanceSection::Search => &mut self.search_operation,
            LanceSection::Detective
            | LanceSection::SearchLab
            | LanceSection::IndexLab
            | LanceSection::Observatory
            | LanceSection::Media
            | LanceSection::Management
            | LanceSection::Export
            | LanceSection::TimeMachine
            | LanceSection::Ingestion
            | LanceSection::Traces
            | LanceSection::Projects => {
                unreachable!("child sections own their operation states")
            }
        }
    }

    /// Switches to a section from outside the view, such as the command
    /// palette, and takes keyboard focus.
    pub fn show_section(&mut self, section: LanceSection, cx: &mut Context<Self>) {
        self.set_section(section, cx);
        self.focus_pending = true;
        cx.notify();
    }

    /// Opens Time Machine comparing `from` (`None`: the current version) with
    /// `to`, instead of its default current-vs-previous pair.
    pub fn compare_versions(&mut self, from: Option<u64>, to: u64, cx: &mut Context<Self>) {
        if let Some(view) = &self.time_machine_view {
            view.update(cx, |view, cx| view.preselect_versions(from, to, cx));
        } else {
            self.pending_compare = Some((from, to));
        }
        self.show_section(LanceSection::TimeMachine, cx);
    }

    /// The version Browse → Versions' Compare button compares with the
    /// current one: the selected row, unless it is the newest version.
    fn compare_target(&self) -> Option<u64> {
        compare_target_for(self.selected_version, self.versions.as_ref())
    }

    /// Opens the Maintenance sub-tab of the Indexes section (command palette).
    pub fn show_maintenance(&mut self, cx: &mut Context<Self>) {
        self.indexes_maintenance = true;
        self.show_section(LanceSection::Indexes, cx);
    }

    /// Jumps to a strip group (⌘1–⌘4, the palette), landing on the section
    /// that group showed last.
    pub fn show_group(&mut self, group: LanceSectionGroup, cx: &mut Context<Self>) {
        let section = self.section_memory.section_for(group);
        self.show_section(section, cx);
    }

    /// Jumps to a group from the keyboard on the group strip itself, which
    /// keeps keyboard focus so the arrow keys can carry on.
    pub(super) fn show_group_from_strip(
        &mut self,
        group: LanceSectionGroup,
        cx: &mut Context<Self>,
    ) {
        let section = self.section_memory.section_for(group);
        self.set_section(section, cx);
        self.strip_focus_pending = true;
        cx.notify();
    }

    fn set_section(&mut self, section: LanceSection, cx: &mut Context<Self>) {
        self.section_memory.remember(section);
        if self.section != section {
            self.section = section;
            self.search_lab_dirty = true;
            if section == LanceSection::Schema {
                self.schema_tools.profiles_dirty = true;
            }
            self.reset_inspector_focus();
            self.inspector_expanded = false;
            cx.notify();
        }
    }
}

fn compare_target_for(selected: Option<u64>, versions: Option<&VersionList>) -> Option<u64> {
    let newest = versions?
        .versions
        .iter()
        .map(|version| version.version)
        .max()?;
    selected.filter(|version| *version != newest)
}

impl Drop for LanceTableView {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn retrieval_config(request: &SearchRequest, model: ModelRef, dataset: DatasetRef) -> SearchConfig {
    let metric = match request.metric {
        DistanceMetric::L2 => VectorMetric::Euclidean,
        DistanceMetric::Cosine => VectorMetric::Cosine,
        DistanceMetric::Dot => VectorMetric::DotProduct,
        DistanceMetric::Hamming => VectorMetric::Hamming,
    };
    let mut config = SearchIntent::raw_vector(
        dataset,
        model,
        request.vector_column.clone(),
        metric,
        request
            .vector
            .iter()
            .map(|value| f64::from(*value))
            .collect(),
        request.k,
    );
    config.execution = match request.mode {
        SearchMode::Exact => ExecutionMode::Exact,
        SearchMode::Approximate => ExecutionMode::Approximate,
    };
    config.filters = request
        .filter
        .as_ref()
        .map(|expression| {
            vec![FilterSpec {
                expression: expression.clone(),
                stage: if request.prefilter {
                    FilterStage::PreFilter
                } else {
                    FilterStage::PostFilter
                },
            }]
        })
        .unwrap_or_default();
    config
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod group_tests;

#[cfg(test)]
mod nav_tier_tests;

#[cfg(test)]
mod point_grid_tests;

#[cfg(test)]
#[path = "ux_localization_tests.rs"]
mod ux_localization_tests;
