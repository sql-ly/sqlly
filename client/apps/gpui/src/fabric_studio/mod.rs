//! Fabric Studio workbench tab: inventory, item definitions, endpoint schema
//! drift, workspace snapshots, job runs and evidence-labeled lineage for
//! Microsoft Fabric, and the sections under `panels/`. A change is sent to
//! Fabric only after the user confirmed it.
//!
//! Layout follows the shape brief in `docs/features/fabric-studio-design-brief.md`:
//! one canvas, a section rail, hairline splits, amber only for each
//! section's primary action.

mod access;
pub mod access_state;
mod analysis_panels;
mod banners;
pub mod columns;
mod columns_ui;
mod definition_ui;
pub mod drift_endpoint;
mod drift_ui;
pub mod endpoint;
mod entry_list;
mod environments;
pub(crate) mod grid_cache;
mod inventory_ui;
mod lineage_ui;
mod live;
mod panels;
mod pickers;
#[cfg(not(target_arch = "wasm32"))]
mod run_store;
pub mod run_view;
mod runs_ui;
#[cfg(not(target_arch = "wasm32"))]
mod snapshot_store;
mod snapshots_ui;
pub mod state;
#[cfg(not(target_arch = "wasm32"))]
mod store_fs;
mod table_health;
#[cfg(not(target_arch = "wasm32"))]
mod transport;

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;

use chrono::{DateTime, Utc};
use gpui::{
    AnyElement, App, ClipboardItem, Context, Div, Entity, EventEmitter, FocusHandle, Focusable,
    FontWeight, Hsla, IntoElement, KeyBinding, KeyDownEvent, ParentElement, Render, ScrollHandle,
    SharedString, Stateful, StatefulInteractiveElement, Styled, Subscription, Window, actions,
    canvas, div, prelude::*, px, relative,
};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{
    SearchableVec, Select, SelectEvent, SelectGroup, SelectItem, SelectState,
};
use gpui_component::tooltip::Tooltip;
use gpui_component::{Disableable as _, Icon, IconName, Selectable as _, Sizable as _};
use sqlly_fabric::definition::{DecodedDefinition, PartKind, PartProblem, PathProblem};
use sqlly_fabric::drift::{ColumnVerdict, Finding};
use sqlly_fabric::export::{ExportFormat, export_inventory};
use sqlly_fabric::jobs::{
    BarMark, BarTone, JobInstance, JobStatus, RunDuration, StatusShape, Timeline, run_duration,
    timeline,
};
use sqlly_fabric::lineage::{Confidence, Direction, EdgeKind, LineageRow};
use sqlly_fabric::rest::ApiError;
use sqlly_fabric::snapshot::{
    DiffLine, ItemChange, LineDiff, MatchBasis, PartChangeKind, Snapshot, markdown_report,
};
use sqlly_fabric::{
    Environment, FactSource, Inventory, Item, ItemType, Operation, ResourceKey, Support, Workspace,
    documented_support,
};

use crate::icon_catalog::AppIcon;
use crate::localization::{format as tf, text as t};
use crate::segmented::segmented_control;
use crate::segmented::{segment_shell, segmented_keys, segmented_track};
use crate::theme::Theme;
use definition_ui::PartView;
use drift_ui::{DriftEntry, drift_picker_detail, split_table_name};
use gpui::rems;
use inventory_ui::InventoryRows;
use lineage_ui::LINEAGE_SPLIT_WIDTH;
#[cfg(not(target_arch = "wasm32"))]
use live::DEFINITION_CONCURRENCY;
#[cfg(not(target_arch = "wasm32"))]
use live::observed_lineage;
use live::{LINEAGE_LOAD_BUDGET, Op};
use pickers::{ItemPicker, PickerOption, RunItemPicker, SnapshotPicker};
use runs_ui::{RUNS_JOB_TYPE_WIDTH, RunsCache};
use snapshots_ui::DiffEntry;
use sqlly_fabric::drift::NextStep;
use sqlly_fabric::snapshot::{changed_span, pair_changed_lines};
use state::{
    ChipState, DriftTarget, Failure, FailureAction, Load, Mode, RunFilter, RunReason,
    SAMPLE_AFTER_LABEL, SAMPLE_BEFORE_LABEL, Section, Severity, StudioState, diff_rows, item_icon,
    listing_failure_key, middle_ellipsis, run_reason, workspace_heading,
};

actions!(
    fabric_studio,
    [
        SelectNextRow,
        SelectPreviousRow,
        OpenSelectedRow,
        FocusFilter,
        GoBack,
        CopyCurrentPart,
        CloseRow,
        MoveLeft,
        MoveRight
    ]
);

/// Key context of the Fabric Studio tab.
pub const KEY_CONTEXT: &str = "FabricStudio";

/// List keys of the Fabric Studio tab: arrows and Enter in the Workspaces,
/// Job runs and snapshot lists, the find chord for the section filter, and
/// Alt+Left back to the item an inspector button jumped from.
pub fn register_keybindings(cx: &mut App) {
    let c = Some(KEY_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("down", SelectNextRow, c),
        KeyBinding::new("up", SelectPreviousRow, c),
        KeyBinding::new("enter", OpenSelectedRow, c),
        KeyBinding::new("alt-left", GoBack, c),
        // Esc closes an open run; Left/Right step runs in time or switch
        // the Lineage direction. All three pass through when unused.
        KeyBinding::new("escape", CloseRow, c),
        KeyBinding::new("left", MoveLeft, c),
        KeyBinding::new("right", MoveRight, c),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-f", FocusFilter, c),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-f", FocusFilter, c),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-c", CopyCurrentPart, c),
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-c", CopyCurrentPart, c),
    ]);
}

/// What a failure's Retry button re-runs.
#[derive(Clone)]
enum RetryTarget {
    Inventory,
    Definition(ResourceKey),
    Runs,
    Schedules,
    Capture,
    /// Loads a section under `panels/` again.
    Panel(Section),
    /// No retry for this surface.
    Nothing,
}

#[derive(Clone, Debug)]
pub enum FabricStudioEvent {
    OpenSqlInNewTab(String),
    /// Open a SQL tab connected to an item's SQL endpoint, prefilled with
    /// `sql` when given. Nothing runs until the user presses Run.
    OpenEndpointSql {
        conn: endpoint::EndpointConnection,
        sql: Option<String>,
    },
    /// Open a KQL tab connected to an eventhouse or KQL database's query URI,
    /// prefilled with `kql` when given. Nothing runs until the user presses Run.
    OpenEndpointKql {
        conn: endpoint::EndpointConnection,
        kql: Option<String>,
    },
    /// Open a local zero-CU DuckDB query tab prefilled with OneLake `abfss://`
    /// SQL. Nothing runs until the user presses Run.
    OpenDuckDbQuery {
        title: String,
        sql: String,
    },
    /// Read the SQL analytics endpoint columns of `tables` (live Schema
    /// drift); the app answers through
    /// [`FabricStudioView::apply_endpoint_columns`].
    ReadEndpointColumns {
        lakehouse: ResourceKey,
        /// The load the read was asked in; handed back with the answer.
        generation: u64,
        conn: endpoint::EndpointConnection,
        tables: Vec<drift_endpoint::EndpointTable>,
    },
    /// Run a read-only query on an item's SQL endpoint for a section under
    /// `panels/`; the app answers through
    /// [`FabricStudioView::apply_panel_query`].
    RunPanelQuery {
        section: Section,
        /// Which of the section's queries this is; handed back.
        request: u64,
        generation: u64,
        conn: endpoint::EndpointConnection,
        sql: String,
        row_cap: usize,
    },
    /// Read the views, procedures and table columns of a store's SQL catalog
    /// (live Lineage by column); the app answers through
    /// [`FabricStudioView::apply_endpoint_sql`].
    ReadEndpointSql {
        store: ResourceKey,
        /// Handed back with the answer.
        request: u64,
        conn: endpoint::EndpointConnection,
    },
    /// Open the Microsoft Entra Users dialog to add or refresh an account.
    ManageAccounts,
}

impl EventEmitter<FabricStudioEvent> for FabricStudioView {}

/// What the live path needs from the app: signed-in Entra accounts and the
/// shared token minter.
#[derive(Clone)]
pub struct LiveAccess {
    pub accounts: Vec<sqlly_core::EntraAccountBinding>,
    pub provider: crate::azure_sql_token::EntraSqlTokenProvider,
}

pub struct FabricStudioView {
    pub state: StudioState,
    live: Option<LiveAccess>,
    account_select: Entity<SelectState<Vec<String>>>,
    /// The account the dropdown shows.
    selected_account: Option<usize>,
    /// The account the live data on show was loaded with. Every follow-up
    /// request and every save uses it, so data never crosses accounts.
    live_account: Option<sqlly_core::EntraAccountBinding>,
    /// Live requests still running, by ID. Dropped (which cancels them) on
    /// every new load, sample or account.
    live_tasks: std::collections::HashMap<u64, gpui::Task<()>>,
    /// Requests that finished; their entries leave `live_tasks` on the next
    /// request.
    finished_tasks: Vec<u64>,
    next_task: u64,
    /// Confirmed changes on their way, by request ID. A new load or account
    /// leaves them running, and their outcome is shown in `banners`.
    #[cfg(not(target_arch = "wasm32"))]
    write_tasks: std::collections::HashMap<u64, banners::WriteTask>,
    /// Lines above every section.
    banners: banners::Banners,
    /// The lineage build running in the background; a newer one replaces it.
    lineage_task: Option<gpui::Task<()>>,
    /// The snapshot comparison running in the background, with the pair
    /// revision it is for.
    diff_task: Option<(u64, gpui::Task<()>)>,
    /// Set when the app's account list changed; the select is rebuilt on the
    /// next render, which has the window it needs.
    accounts_dirty: bool,
    filter_input: Entity<InputState>,
    /// Tenant-wide definition search bar in the Definition section.
    def_search_input: Entity<InputState>,
    def_search_query: String,
    /// Item switcher in the Definition and Lineage headers.
    item_picker: Entity<ItemPicker>,
    /// (generation, inventory revision, Definition-only list) the item
    /// picker was last filled from.
    item_picker_sig: Option<(u64, u64, bool)>,
    /// Selection last pushed into the item picker, so an item the picker
    /// does not list is not re-pushed (and its search cleared) every frame.
    item_picker_value: Option<ResourceKey>,
    /// Item filter in the Job runs header.
    run_item_picker: Entity<RunItemPicker>,
    /// Serial of the runs cache the run item filter was last filled from.
    run_item_sig: Option<u64>,
    /// "Before" and "After" pickers above the snapshot list.
    snap_before: Entity<SnapshotPicker>,
    snap_after: Entity<SnapshotPicker>,
    /// (generation, snapshot revision) the snapshot pickers were filled
    /// from.
    snap_sig: Option<(u64, u64)>,
    /// Drift table chooser when there are too many tables for a segmented
    /// control.
    drift_picker: Entity<SnapshotPicker>,
    /// (generation, drift revision) the drift picker was last filled from.
    drift_sig: Option<(u64, u64)>,
    /// Live drift: the SQL endpoint read per lakehouse while it runs or
    /// after it failed.
    drift_endpoint: drift_endpoint::EndpointReads,
    /// Live drift: the endpoint metadata refresh per lakehouse.
    drift_refresh: drift_endpoint::EndpointRefreshes,
    /// Schema drift pane width and the segment font's digit advance at the
    /// last paint, so the table chooser and SQL button fit the header.
    drift_metrics: Rc<Cell<(f32, f32)>>,
    /// The Schema drift page as a virtual list, for (load generation,
    /// drift revision, table on show).
    drift_list: entry_list::EntryList<DriftEntry, (u64, u64, usize)>,
    /// The snapshot comparison as a virtual list, for (load generation,
    /// comparison revision, change filter), and the keyboard cursor it was
    /// last scrolled to.
    diff_list: entry_list::EntryList<DiffEntry, (u64, u64, Option<ItemChange>)>,
    diff_cursor_shown: Cell<Option<usize>>,
    /// The Environments page as a virtual list, for (load generation,
    /// pipeline, source stage, target stage).
    env_list: entry_list::EntryList<environments::EnvEntry, (u64, Option<String>, usize, usize)>,
    /// Keyboard focus of the drift table chooser (Left/Right switch tables).
    drift_tabs_focus: FocusHandle,
    /// Table health grid, rebuilt when a read finishes.
    health_grid: table_health::HealthGridCell,
    /// Keyboard focus of the snapshot change chips (Left/Right filter).
    chips_focus: FocusHandle,
    /// Width of the section area at the last paint, in unscaled pixels.
    content_width: Rc<Cell<f32>>,
    /// Bumped on every mode switch; async results from an older generation
    /// are dropped so data never crosses identities.
    generation: u64,
    /// Short confirmation shown after a copy action.
    notice: Option<&'static str>,
    /// SQL and Kusto endpoint lookups of the current load.
    endpoints: endpoint::Endpoints,
    /// Workspaces list (virtual: only rows in view are drawn), kept on the
    /// keyboard-selected row.
    inventory_list: gpui::ListState,
    inventory_rows: std::cell::RefCell<Option<Rc<InventoryRows>>>,
    /// Job runs list (virtual), kept on the cursor run (keys, timeline
    /// clicks), and the row set it was last laid out for: (runs serial,
    /// row of the open run).
    runs_list: gpui::ListState,
    runs_list_sig: Cell<Option<(u64, Option<usize>)>>,
    runs_cache: std::cell::RefCell<Option<Rc<RunsCache>>>,
    runs_serial: Cell<u64>,
    /// The definition part on show, prepared for display, and the virtual
    /// list of its lines when they wrap.
    part_view: std::cell::RefCell<Option<Rc<PartView>>>,
    part_lines: gpui::ListState,
    part_scroll: gpui::UniformListScrollHandle,
    /// `(part_path, 1-based line)` jumped to from a BPA finding.
    highlighted_part_line: Option<(String, usize)>,
    /// Lineage list scroll (the list of the current direction), kept on the
    /// keyboard cursor.
    lineage_scroll: ScrollHandle,
    /// Scroll of the section rail, and the section it was last scrolled to.
    rail_scroll: ScrollHandle,
    rail_shown: Cell<Option<Section>>,
    /// The note on how lineage is found, opened from the coverage line.
    lineage_note_open: bool,
    /// Lineage by column.
    columns: columns::ColumnsUi,
    /// The Scheduled view's grid and a signature of the rows it shows.
    schedule_grid: grid_cache::GridCache<u64, Entity<sqlly_datatable::SqllyDataTable>>,
    /// Whether the tab itself (not a field inside it) had keyboard focus at
    /// the last render: the keyboard-selected row shows its focus ring.
    list_focused: bool,
    /// Access and connections widgets (filter input, grids).
    access_ui: access::AccessUi,
    /// State of the sections under `panels/`.
    panels: panels::Panels,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for FabricStudioView {
    fn focus_handle(&self, _cx: &gpui::App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

fn s(v: f32) -> gpui::Pixels {
    px(Theme::scaled(v))
}

fn mono() -> SharedString {
    Theme::editor_font_family().into()
}

fn utc(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn icon(i: AppIcon, color: Hsla) -> Icon {
    Icon::empty()
        .path(i.path())
        .size(px(Theme::inline_icon_size()))
        .text_color(color)
}

impl FabricStudioView {
    pub fn new(live: Option<LiveAccess>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let names: Vec<String> = live
            .as_ref()
            .map(|l| {
                l.accounts
                    .iter()
                    .map(|a| a.username.clone().unwrap_or_else(|| a.account_id.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let has_accounts = !names.is_empty();
        let account_select = cx.new(|cx| SelectState::new(names, None, window, cx));
        if has_accounts {
            account_select.update(cx, |st, cx| {
                st.set_selected_index(Some(gpui_component::IndexPath::new(0)), window, cx)
            });
        }
        let filter_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "fabric_studio.inventory.filter_placeholder",
            ))
        });
        let def_search_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "fabric_studio.definition.search_placeholder",
            ))
        });
        let item_picker = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
        let run_item_picker = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
        let snap_picker = |window: &mut Window, cx: &mut Context<Self>| {
            cx.new(|cx| {
                SelectState::new(
                    SearchableVec::new(Vec::<PickerOption<usize>>::new()),
                    None,
                    window,
                    cx,
                )
            })
        };
        let snap_before = snap_picker(window, cx);
        let snap_after = snap_picker(window, cx);
        let drift_picker = cx.new(|cx| {
            SelectState::new(
                SearchableVec::new(Vec::<PickerOption<usize>>::new()),
                None,
                window,
                cx,
            )
            .searchable(true)
        });
        let columns = columns::ColumnsUi::new(window, cx);
        let subs = vec![
            cx.subscribe_in(
                &columns.table_picker,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<
                    SearchableVec<PickerOption<sqlly_fabric::column_lineage::graph::DatasetId>>,
                >,
                 _w,
                 cx| {
                    if let SelectEvent::Confirm(Some(id)) = ev {
                        this.pick_lineage_table(*id, cx);
                    }
                },
            ),
            cx.subscribe_in(
                &columns.column_picker,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<SearchableVec<PickerOption<String>>>,
                 _w,
                 cx| {
                    if let SelectEvent::Confirm(Some(name)) = ev {
                        this.pick_lineage_column(name.clone(), cx);
                    }
                },
            ),
            cx.subscribe_in(
                &drift_picker,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<SearchableVec<PickerOption<usize>>>,
                 _w,
                 cx| {
                    if let SelectEvent::Confirm(Some(ix)) = ev {
                        this.state.selected_table = *ix;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &snap_before,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<SearchableVec<PickerOption<usize>>>,
                 _w,
                 cx| {
                    if let SelectEvent::Confirm(Some(ix)) = ev {
                        this.state.set_before(*ix);
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &snap_after,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<SearchableVec<PickerOption<usize>>>,
                 _w,
                 cx| {
                    if let SelectEvent::Confirm(Some(ix)) = ev {
                        this.state.set_after(*ix);
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &item_picker,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<SearchableVec<SelectGroup<PickerOption<ResourceKey>>>>,
                 _w,
                 cx| {
                    let SelectEvent::Confirm(Some(key)) = ev else {
                        return;
                    };
                    this.pick_item(key.clone(), cx);
                },
            ),
            cx.subscribe_in(
                &run_item_picker,
                window,
                |this: &mut Self,
                 _,
                 ev: &SelectEvent<SearchableVec<PickerOption<Option<ResourceKey>>>>,
                 _w,
                 cx| {
                    let SelectEvent::Confirm(value) = ev;
                    this.state.run_item = value.clone().flatten();
                    cx.notify();
                },
            ),
            cx.subscribe_in(
                &filter_input,
                window,
                |this: &mut Self, input, ev: &InputEvent, _w, cx| {
                    if let InputEvent::Change = ev {
                        this.state.set_filter(input.read(cx).value().to_string());
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &def_search_input,
                window,
                |this: &mut Self, input, ev: &InputEvent, _w, cx| {
                    if let InputEvent::Change = ev {
                        this.def_search_query = input.read(cx).value().to_string();
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &account_select,
                window,
                |this: &mut Self, select, ev: &SelectEvent<Vec<String>>, _w, cx| {
                    let SelectEvent::Confirm(_) = ev;
                    let chosen = select.read(cx).selected_index(cx).map(|i| i.row);
                    this.choose_account(chosen, cx);
                },
            ),
        ];
        Self {
            state: StudioState::new(),
            live,
            account_select,
            selected_account: has_accounts.then_some(0),
            live_account: None,
            live_tasks: Default::default(),
            finished_tasks: Vec::new(),
            next_task: 0,
            #[cfg(not(target_arch = "wasm32"))]
            write_tasks: Default::default(),
            banners: Default::default(),
            rail_scroll: ScrollHandle::new(),
            rail_shown: Cell::new(None),
            lineage_task: None,
            diff_task: None,
            accounts_dirty: false,
            filter_input,
            def_search_input,
            def_search_query: String::new(),
            item_picker,
            item_picker_sig: None,
            item_picker_value: None,
            run_item_picker,
            run_item_sig: None,
            snap_before,
            snap_after,
            snap_sig: None,
            drift_picker,
            drift_sig: None,
            drift_endpoint: Default::default(),
            drift_refresh: Default::default(),
            drift_metrics: Rc::new(Cell::new((0.0, 0.0))),
            drift_list: entry_list::EntryList::new(),
            diff_list: entry_list::EntryList::new(),
            diff_cursor_shown: Cell::new(None),
            env_list: entry_list::EntryList::new(),
            drift_tabs_focus: cx.focus_handle(),
            health_grid: Default::default(),
            chips_focus: cx.focus_handle(),
            content_width: Rc::new(Cell::new(0.0)),
            generation: 0,
            notice: None,
            endpoints: endpoint::Endpoints::default(),
            inventory_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(400.0)),
            inventory_rows: Default::default(),
            runs_list: gpui::ListState::new(0, gpui::ListAlignment::Top, px(400.0)),
            runs_list_sig: Cell::new(None),
            runs_cache: Default::default(),
            runs_serial: Cell::new(0),
            part_view: Default::default(),
            part_lines: gpui::ListState::new(0, gpui::ListAlignment::Top, px(400.0)),
            part_scroll: gpui::UniformListScrollHandle::new(),
            highlighted_part_line: None,
            lineage_scroll: ScrollHandle::new(),
            lineage_note_open: false,
            columns,
            schedule_grid: Default::default(),
            list_focused: false,
            access_ui: access::AccessUi::default(),
            panels: panels::Panels::new(window, cx),
            focus_handle: cx.focus_handle(),
            _subscriptions: subs,
        }
    }

    // ---- actions ---------------------------------------------------------

    pub fn load_sample(&mut self, cx: &mut Context<Self>) {
        self.next_generation();
        self.notice = None;
        self.state.load_sample(Utc::now());
        // Live data that was not set aside is gone, and its account with it.
        if self.state.before_sample.is_none() {
            self.live_account = None;
        }
        cx.notify();
    }

    fn leave_sample(&mut self, cx: &mut Context<Self>) {
        self.next_generation();
        self.notice = None;
        self.state.leave_sample();
        if !matches!(self.state.mode, Mode::Live { .. }) {
            self.live_account = None;
        }
        cx.notify();
    }

    fn select_section(&mut self, section: Section, cx: &mut Context<Self>) {
        self.state.section = section;
        self.state.back_to = None;
        self.notice = None;
        if section == Section::DevOps {
            // It shows the newest alert itself.
            self.banners.drop_alerts();
        }
        cx.notify();
    }

    fn select_item(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        self.state.select_item(key);
        cx.notify();
    }

    /// Switching item from a section header: the same selection as a click
    /// in Workspaces, plus the definition load the Definition section needs.
    fn pick_item(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        self.select_item(key, cx);
        if self.state.section == Section::Definition {
            self.load_definition_if_needed(cx);
        }
    }

    fn copy(&mut self, text: String, notice: &'static str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notice = Some(notice);
        cx.notify();
    }

    fn export(&mut self, format: ExportFormat, cx: &mut Context<Self>) {
        if let Some(inv) = self.state.inventory.ready() {
            let text = export_inventory(inv, format);
            self.copy(text, "fabric_studio.notices.inventory_copied", cx);
        }
    }

    fn view_definition(&mut self, cx: &mut Context<Self>) {
        self.state.jump_from_inspector(Section::Definition);
        self.notice = None;
        self.load_definition_if_needed(cx);
        cx.notify();
    }

    /// "Job runs" or "Lineage" in the inspector: the section for the
    /// selected item, with a way back to it.
    fn jump_from_inspector(&mut self, section: Section, cx: &mut Context<Self>) {
        self.state.jump_from_inspector(section);
        self.notice = None;
        cx.notify();
    }

    /// Back link or Alt+Left: Workspaces with the jumped-from item selected.
    fn go_back(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.state.go_back() {
            return false;
        }
        self.notice = None;
        self.scroll_inventory_to_selection();
        cx.notify();
        true
    }

    /// "Clear filter" in the no-match state: empties the field and the
    /// filter.
    fn clear_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.state.set_filter(String::new());
        cx.notify();
    }

    /// Up/Down in the current section's list; `None` when the section has no
    /// keyboard list.
    fn move_row(&mut self, delta: isize) -> Option<bool> {
        let moved = match self.state.section {
            Section::Inventory => {
                let moved = self.state.move_inventory(delta);
                if moved {
                    self.scroll_inventory_to_selection();
                }
                moved
            }
            Section::Runs if self.state.run_view.view == run_view::RunsView::Runs => {
                let moved = self.state.move_run(delta);
                if moved {
                    self.scroll_runs_to_cursor();
                }
                moved
            }
            Section::Lineage if self.columns.on => self.move_column_cursor(delta),
            Section::Lineage => {
                let moved = self.state.move_lineage(delta);
                if moved {
                    self.scroll_lineage_to_cursor();
                }
                moved
            }
            Section::Snapshots => self.state.move_diff(delta),
            Section::Definition => self.state.move_definition(delta),
            _ => return None,
        };
        Some(moved)
    }

    /// List keys act only while the tab itself has focus, so the filter
    /// field and pickers keep their own arrows and Enter.
    fn on_select_next(&mut self, _: &SelectNextRow, window: &mut Window, cx: &mut Context<Self>) {
        self.on_step(1, window, cx);
    }

    fn on_select_previous(
        &mut self,
        _: &SelectPreviousRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.on_step(-1, window, cx);
    }

    fn on_step(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            cx.propagate();
            return;
        }
        match self.move_row(delta) {
            Some(true) => cx.notify(),
            Some(false) => {}
            None => cx.propagate(),
        }
    }

    fn on_open_selected(
        &mut self,
        _: &OpenSelectedRow,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.focus_handle.is_focused(window) {
            cx.propagate();
            return;
        }
        let changed = match self.state.section {
            Section::Inventory => {
                let changed = self.state.activate_inventory();
                if changed {
                    self.scroll_inventory_to_selection();
                }
                changed
            }
            Section::Runs if self.state.run_view.view == run_view::RunsView::Runs => {
                let changed = self.state.toggle_run();
                if changed {
                    self.scroll_runs_to_cursor();
                }
                changed
            }
            Section::Lineage if self.columns.on => self.toggle_column_row(None),
            Section::Lineage => {
                let changed = self.state.activate_lineage();
                if changed {
                    self.scroll_lineage_to_cursor();
                }
                changed
            }
            Section::Snapshots => self.state.toggle_diff(),
            Section::Definition => {
                let changed = self.state.activate_definition();
                if changed {
                    self.load_definition_if_needed(cx);
                }
                changed
            }
            _ => {
                cx.propagate();
                return;
            }
        };
        if changed {
            cx.notify();
        }
    }

    /// The copy chord in Definition copies the part on screen while the tab
    /// itself (not a field) has focus.
    fn on_copy_part(&mut self, _: &CopyCurrentPart, window: &mut Window, cx: &mut Context<Self>) {
        if self.state.section != Section::Definition || !self.focus_handle.is_focused(window) {
            cx.propagate();
            return;
        }
        match self.state.current_part_text() {
            Some(text) => self.copy(text, "fabric_studio.notices.copied", cx),
            None => cx.propagate(),
        }
    }

    /// The find chord: focuses the section's filter field (Workspaces or Access).
    fn on_focus_filter(&mut self, _: &FocusFilter, window: &mut Window, cx: &mut Context<Self>) {
        match self.state.section {
            Section::Inventory if self.state.inventory.ready().is_some() => {
                self.filter_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            Section::Access if self.access_ui.focus_filter(window, cx) => {}
            _ => cx.propagate(),
        }
    }

    fn on_go_back(&mut self, _: &GoBack, window: &mut Window, cx: &mut Context<Self>) {
        if self.go_back(cx) {
            window.focus(&self.focus_handle, cx);
        } else {
            cx.propagate();
        }
    }

    /// Esc in Job runs: closes the open run's details.
    fn on_close_row(&mut self, _: &CloseRow, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_handle.is_focused(window)
            && self.state.section == Section::Runs
            && self.state.run_view.view == run_view::RunsView::Runs
            && self.state.close_run()
        {
            self.scroll_runs_to_cursor();
            cx.notify();
        } else {
            cx.propagate();
        }
    }

    fn on_move_left(&mut self, _: &MoveLeft, window: &mut Window, cx: &mut Context<Self>) {
        self.on_move_side(-1, window, cx);
    }

    fn on_move_right(&mut self, _: &MoveRight, window: &mut Window, cx: &mut Context<Self>) {
        self.on_move_side(1, window, cx);
    }

    /// Left/Right. Job runs: the previous or next run in time, as on the
    /// timeline (the list is newest first). Lineage: the Upstream or
    /// Downstream list (the left and right columns side by side).
    fn on_move_side(&mut self, delta: isize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.focus_handle.is_focused(window) {
            cx.propagate();
            return;
        }
        let changed = match self.state.section {
            Section::Runs if self.state.run_view.view == run_view::RunsView::Runs => {
                let moved = self.state.move_run(-delta);
                if moved {
                    self.scroll_runs_to_cursor();
                }
                moved
            }
            Section::Lineage if self.columns.on => {
                let upstream = delta < 0;
                let changed = self.columns.upstream != upstream;
                self.columns.upstream = upstream;
                changed
            }
            Section::Lineage => self.state.set_lineage_direction(if delta < 0 {
                Direction::Upstream
            } else {
                Direction::Downstream
            }),
            _ => {
                cx.propagate();
                return;
            }
        };
        if changed {
            cx.notify();
        }
    }

    /// For the app status bar while this tab is active: where the data comes
    /// from and how much of it was listed. The status bar is the one place
    /// this line appears; the toolbar only tags sample data.
    pub fn status_text(&self) -> Option<String> {
        let source = self.source_text()?;
        Some(match self.scope_text() {
            Some(scope) => format!("{source} \u{00b7} {scope}"),
            None => source,
        })
    }

    fn source_text(&self) -> Option<String> {
        match &self.state.mode {
            Mode::Idle => None,
            Mode::Sample => Some(t("fabric_studio.toolbar.sample_data_badge")),
            Mode::Live { account } => Some(tf(
                "fabric_studio.toolbar.signed_in_as",
                &[("account", account.as_str())],
            )),
        }
    }

    fn scope_text(&self) -> Option<String> {
        self.state.inventory.ready().map(|inv| {
            let ws = inv.workspaces.len().to_string();
            let items = inv.items.len().to_string();
            if inv.complete {
                tf(
                    "fabric_studio.toolbar.scope_complete",
                    &[("items", &items), ("workspaces", &ws)],
                )
            } else {
                let failed = inv.failed_workspaces.len().to_string();
                tf(
                    "fabric_studio.toolbar.scope_partial",
                    &[("items", &items), ("workspaces", &ws), ("failed", &failed)],
                )
            }
        })
    }

    fn copy_report(&mut self, cx: &mut Context<Self>) {
        let (Some(b), Some(a), Some(d)) = (self.state.before, self.state.after, &self.state.diff)
        else {
            return;
        };
        let report = markdown_report(&self.state.snapshots[b], &self.state.snapshots[a], d);
        self.copy(report, "fabric_studio.notices.report_copied", cx);
    }

    /// Alt+1…Alt+9 pick a section. Ctrl+Alt is AltGr on Windows layouts and
    /// types characters, so it is left alone, as is typing in the filter.
    fn on_key_down(&mut self, ev: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let ks = &ev.keystroke;
        let m = &ks.modifiers;
        if m.alt
            && !m.control
            && !m.platform
            && !self
                .filter_input
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
            && !self.access_ui.is_filter_focused(window, cx)
            && let Some(section) = ks.key.parse::<usize>().ok().and_then(Section::for_digit)
        {
            self.select_section(section, cx);
            cx.stop_propagation();
        }
    }

    // ---- chrome ------------------------------------------------------------

    /// Account and data-source controls. One label per account state:
    /// "Add Entra account…" with none, "Entra accounts…" with some. On the
    /// first-open screen the centre owns sign-in and the sample, so the
    /// toolbar does not repeat them.
    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let has_accounts = self.live.as_ref().is_some_and(|l| !l.accounts.is_empty());
        let first_run = self.state.shows_first_run();
        let loading = self.state.inventory.is_loading();
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .px(s(12.0))
            .py(s(8.0))
            .border_b_1()
            .border_color(Theme::border());
        if has_accounts {
            row = row
                .child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.toolbar.account_label")),
                )
                .child(
                    div()
                        .w(s(240.0))
                        .min_w(s(120.0))
                        .flex_shrink_1()
                        .child(Select::new(&self.account_select).small()),
                );
        }
        if self.live.is_some() && (has_accounts || !first_run) {
            let button = self.account_button("fabric-manage-accounts", cx);
            row = row.child(if has_accounts {
                button.ghost()
            } else {
                button.outline()
            });
        }
        if has_accounts && !first_run {
            row = row.child(primary_button(
                Button::new("fabric-load-live")
                    .small()
                    .label(t("fabric_studio.toolbar.load_workspaces"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_live(cx))),
                loading || self.selected_account.is_none(),
            ));
        }
        if self.state.is_sample() {
            row = row.child(
                Button::new("fabric-leave-sample")
                    .small()
                    .outline()
                    .label(t("fabric_studio.toolbar.leave_sample"))
                    .tooltip(t("fabric_studio.toolbar.leave_sample_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.leave_sample(cx))),
            );
        } else if !first_run {
            row = row.child(
                Button::new("fabric-load-sample")
                    .small()
                    .outline()
                    .label(open_sample_label())
                    .on_click(cx.listener(|this, _, _, cx| this.load_sample(cx))),
            );
        }
        row = row.child(div().flex_1());
        if let Some(key) = self.notice {
            row = row.child(div().text_color(Theme::text_dim()).child(t(key)));
        }
        row.when(self.state.is_sample(), |r| r.child(sample_data_tag()))
    }

    /// Opens the Entra Users dialog, labelled for whether an account exists
    /// yet (toolbar and first-open screen alike).
    fn account_button(&self, id: &'static str, cx: &mut Context<Self>) -> Button {
        let has_accounts = self.live.as_ref().is_some_and(|l| !l.accounts.is_empty());
        Button::new(id)
            .small()
            .label(t(if has_accounts {
                "fabric_studio.toolbar.manage_accounts"
            } else {
                "fabric_studio.states.add_account_button"
            }))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(FabricStudioEvent::ManageAccounts)))
    }

    fn render_nav_rail(&self, cx: &mut Context<Self>) -> Stateful<Div> {
        let section = self.state.section;
        if self.rail_shown.replace(Some(section)) != Some(section) {
            self.rail_scroll.scroll_to_item(section.rail_row());
        }
        // Wide enough for "Access and connections" and its Alt+8 hint.
        let mut rail = div()
            .w(s(256.0))
            .flex_none()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .p(s(8.0))
            .border_r_1()
            .border_color(Theme::border())
            .id("fabric-nav-rail")
            .track_scroll(&self.rail_scroll)
            .overflow_y_scroll();
        // Every row is a direct child that never shrinks: a short window
        // scrolls the rail, and `Section::rail_row` counts the children.
        let rows = Section::GROUPS.into_iter().enumerate().flat_map(|(ix, g)| {
            std::iter::once(Err((ix, g.label_key))).chain(g.sections.iter().copied().map(Ok))
        });
        for (idx, row) in rows.enumerate() {
            let sec = match row {
                Ok(sec) => sec,
                Err((ix, label_key)) => {
                    rail = rail.child(
                        div()
                            .flex_none()
                            .when(ix > 0, |d| d.pt(s(10.0)))
                            .pb(s(2.0))
                            .px(s(10.0))
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text_dim())
                            .child(t(label_key)),
                    );
                    continue;
                }
            };
            let active = section == sec;
            let glyph = match sec {
                Section::Inventory => AppIcon::Organization,
                Section::Definition => AppIcon::Inspect,
                Section::Drift => AppIcon::DiffResults,
                Section::Snapshots => AppIcon::History,
                Section::Runs => AppIcon::Play,
                Section::Lineage => AppIcon::PlanMap,
                Section::Health => AppIcon::Diagnostics,
                Section::Access => AppIcon::Lock,
                Section::Environments => AppIcon::TrackDifference,
                other => panels::icon(other),
            };
            let ink = Theme::selection_fg(active, Theme::text_dim());
            rail = rail.child(
                div()
                    .id(("fabric-nav", idx))
                    .flex_none()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .h(px(Theme::row_height() + Theme::scaled(4.0)))
                    .px(s(10.0))
                    .rounded(s(4.0))
                    .cursor_pointer()
                    .text_color(ink)
                    .map(|d| {
                        if active {
                            d.bg(Theme::selection_fill())
                                .hover(|st| st.bg(Theme::selection_hover_fill()))
                        } else {
                            d.hover(|st| st.bg(Theme::row_hover()).text_color(Theme::text()))
                        }
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        this.select_section(sec, cx);
                    }))
                    .child(icon(glyph, ink))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(t(sec.label_key())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::selection_fg(active, Theme::text_dim()))
                            .children(sec.digit().map(section_shortcut)),
                    ),
            );
        }
        rail
    }

    // ---- shared blocks --------------------------------------------------------

    fn render_center_state(
        &self,
        glyph: AppIcon,
        title: String,
        body: String,
        action: Option<Button>,
    ) -> AnyElement {
        match action {
            Some(a) => crate::empty_state::render(glyph, title, body, a).into_any_element(),
            None => div()
                .size_full()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(s(6.0))
                .p(s(24.0))
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(Theme::text())
                        .child(title),
                )
                .child(
                    div()
                        .max_w(s(520.0))
                        .whitespace_normal()
                        .text_center()
                        .text_color(Theme::text_dim())
                        .child(body),
                )
                .into_any_element(),
        }
    }

    /// Empty state inside a pane that has siblings (a column header, a
    /// list above): top-aligned and left-aligned like the rows it replaces,
    /// never floating mid-pane.
    fn render_pane_empty(&self, title: String, body: String) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .px(s(16.0))
            .py(s(12.0))
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(title),
            )
            .when(!body.is_empty(), |d| {
                d.child(
                    div()
                        .max_w(s(520.0))
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(body),
                )
            })
            .into_any_element()
    }

    /// First open: the real path leads. No Entra account: add one (primary)
    /// or open the sample tenant. With an account: load its workspaces.
    fn render_not_loaded(&self, cx: &mut Context<Self>) -> AnyElement {
        let has_accounts = self.live.as_ref().is_some_and(|l| !l.accounts.is_empty());
        let primary = if has_accounts {
            Some(
                Button::new("fabric-empty-load")
                    .small()
                    .primary()
                    .disabled(self.selected_account.is_none())
                    .label(t("fabric_studio.toolbar.load_workspaces"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_live(cx))),
            )
        } else if self.live.is_some() {
            Some(
                self.account_button("fabric-empty-add-account", cx)
                    .primary(),
            )
        } else {
            None
        };
        let sample = Button::new("fabric-empty-sample")
            .small()
            .label(open_sample_label())
            .on_click(cx.listener(|this, _, _, cx| this.load_sample(cx)));
        // Without live access (web build) the sample is the only path.
        let sample = if primary.is_some() {
            sample.outline()
        } else {
            sample.primary()
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .p(s(24.0))
            .child(
                div()
                    .size(s(crate::empty_state::ICON_TILE))
                    .rounded(s(8.0))
                    .bg(Theme::row_hover())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(icon(AppIcon::Organization, Theme::text_dim()).size(s(20.0))),
            )
            .child(
                div()
                    .mt(s(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(t("fabric_studio.states.empty_title")),
            )
            .child(
                div()
                    .mt(s(4.0))
                    .max_w(s(520.0))
                    .whitespace_normal()
                    .text_center()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.states.empty_body")),
            )
            .child(
                div()
                    .mt(s(14.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .children(primary)
                    .child(sample),
            )
            .into_any_element()
    }

    /// A failure in the product's words, with a glyph for its severity and
    /// its one action: Retry re-runs `retry`; sign-in problems open Entra
    /// accounts.
    fn render_failure(
        &self,
        failure: &Failure,
        retry: RetryTarget,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title, body) = failure_text(failure);
        let glyph = match failure.severity() {
            Severity::Info => Icon::empty()
                .path(AppIcon::Info.path())
                .text_color(Theme::text_dim()),
            Severity::Warning => Icon::new(IconName::TriangleAlert).text_color(Theme::warning()),
            Severity::Error => Icon::new(IconName::CircleX).text_color(Theme::error()),
        };
        let action = match (failure.action(), retry) {
            (FailureAction::ManageAccounts, _) => Some(
                Button::new("fabric-failure-accounts")
                    .label(t("fabric_studio.toolbar.manage_accounts"))
                    .on_click(
                        cx.listener(|_, _, _, cx| cx.emit(FabricStudioEvent::ManageAccounts)),
                    ),
            ),
            (FailureAction::Retry, RetryTarget::Nothing) | (FailureAction::None, _) => None,
            (FailureAction::Retry, target) => Some(
                Button::new("fabric-failure-retry")
                    .label(t("fabric_studio.errors.retry"))
                    .on_click(cx.listener(move |this, _, _, cx| this.retry(&target, cx))),
            ),
        };
        let service_note = match failure {
            Failure::Api(ApiError::Forbidden { message, .. }) if !message.trim().is_empty() => {
                Some(message.clone())
            }
            _ => None,
        };
        let request_id = match failure {
            Failure::Api(e) => e.request_id().map(str::to_string),
            _ => None,
        };
        let request_row = request_id.map(|id| {
            let copy_id = id.clone();
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(s(4.0))
                .child(
                    div()
                        .font_family(mono())
                        .text_size(px(Theme::font_size_ratio(0.88)))
                        .text_color(Theme::text_dim())
                        .child(tf(
                            "fabric_studio.errors.request_id_line",
                            &[("request_id", id.as_str())],
                        )),
                )
                .child(
                    Button::new("fabric-failure-copy-request")
                        .xsmall()
                        .ghost()
                        .icon(Icon::empty().path(AppIcon::Copy.path()))
                        .tooltip(t("fabric_studio.errors.copy_request_id"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.copy(copy_id.clone(), "fabric_studio.notices.copied", cx)
                        })),
                )
        });
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(s(6.0))
            .p(s(24.0))
            .child(
                div()
                    .size(s(crate::empty_state::ICON_TILE))
                    .rounded(s(8.0))
                    .bg(Theme::row_hover())
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(glyph.size(s(20.0))),
            )
            .child(
                div()
                    .mt(s(8.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(title),
            )
            .child(
                div()
                    .max_w(s(520.0))
                    .whitespace_normal()
                    .text_center()
                    .text_color(Theme::text_dim())
                    .child(body),
            )
            .when_some(service_note, |d, note| {
                d.child(
                    div()
                        .max_w(s(520.0))
                        .whitespace_normal()
                        .text_center()
                        .text_size(px(Theme::font_size_ratio(0.88)))
                        .text_color(Theme::text_dim())
                        .child(note),
                )
            })
            .when_some(request_row, |d, row| d.child(row))
            .when_some(action, |d, a| {
                d.child(div().mt(s(8.0)).child(a.outline().small()))
            })
            .into_any_element()
    }

    fn retry(&mut self, target: &RetryTarget, cx: &mut Context<Self>) {
        match target {
            RetryTarget::Inventory => self.load_live(cx),
            RetryTarget::Definition(key) => {
                self.state.remove_definition(key);
                self.load_definition_if_needed(cx);
            }
            RetryTarget::Runs => self.load_runs_scoped(cx),
            RetryTarget::Schedules => self.load_schedules(cx),
            RetryTarget::Capture => {
                self.state.capture = Load::NotLoaded;
                self.capture_snapshot(cx);
            }
            RetryTarget::Panel(section) => self.reload_panel(*section, cx),
            RetryTarget::Nothing => {}
        }
        cx.notify();
    }

    /// Every section opens with the same bar: title (the rail's label),
    /// then scope (item or workspace), then controls; callers add a
    /// `flex_1` spacer before right-aligned coverage and actions.
    fn section_header(&self, section: Section, cx: &mut Context<Self>) -> Div {
        let back = self
            .state
            .back_to
            .as_ref()
            .filter(|_| section != Section::Inventory)
            .map(|key| self.item_name(key));
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .min_h(s(44.0))
            .px(s(16.0))
            .py(s(8.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                div()
                    .mr(s(8.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(t(section.label_key())),
            )
            .when_some(back, |d, name| {
                let tip = tf(
                    "fabric_studio.header.back_tooltip",
                    &[("item", name.as_str()), ("shortcut", back_shortcut())],
                );
                d.child(
                    Button::new("fabric-back-link")
                        .xsmall()
                        .ghost()
                        .icon(Icon::empty().path(AppIcon::ChevronLeft.path()))
                        .label(name)
                        .tooltip(tip)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.go_back(cx) {
                                window.focus(&this.focus_handle, cx);
                            }
                        })),
                )
            })
    }

    /// Scope of an item-bound section: type glyph, the item switcher
    /// (showing the item's name), its type and its workspace.
    fn item_scope(&self, item: &Item) -> Div {
        let ws = self
            .state
            .inventory
            .ready()
            .and_then(|inv| inv.workspace(&item.key.workspace_id));
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .child(icon(item_icon(&item.item_type), Theme::text_dim()))
            .child(
                div().w(s(260.0)).child(
                    Select::new(&self.item_picker)
                        .small()
                        .menu_width(s(360.0))
                        .search_placeholder(item_search_placeholder()),
                ),
            )
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(item_type_label(&item.item_type)),
            )
            .when_some(ws, |d, ws| d.child(workspace_scope(&[ws])))
    }

    /// A label/value row. `mono` is for IDs, timestamps and versions; names
    /// and prose stay in the UI font. The copy button sits right after the
    /// value, not at the far edge of the row.
    fn fact_row(
        &self,
        label: String,
        value: String,
        mono_value: bool,
        copy_id: Option<&'static str>,
        cx: &mut Context<Self>,
    ) -> Div {
        self.fact_row_layout(label, value, mono_value, copy_id, false, cx)
    }

    /// [`Self::fact_row`], with the label stacked above the value when
    /// `stacked` (a narrow inspector). Stacked mono IDs are shortened in the
    /// middle so both ends stay readable; Copy still copies the full value.
    fn fact_row_layout(
        &self,
        label: String,
        value: String,
        mono_value: bool,
        copy_id: Option<&'static str>,
        stacked: bool,
        cx: &mut Context<Self>,
    ) -> Div {
        let copy_value = value.clone();
        let shown = if stacked && mono_value && copy_id.is_some() {
            middle_ellipsis(&value, 8, 6)
        } else {
            value
        };
        div()
            .flex()
            .map(|d| {
                if stacked {
                    d.flex_col().items_start().py(s(2.0))
                } else {
                    d.flex_row().items_center().gap(s(12.0))
                }
            })
            .min_w_0()
            .min_h(px(Theme::row_height()))
            .child(
                div()
                    .when(!stacked, |d| d.w(s(132.0)))
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(label),
            )
            .child(
                div()
                    .when(!stacked, |d| d.flex_1())
                    .when(stacked, |d| d.w_full())
                    .min_w_0()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(4.0))
                    .child(
                        div()
                            .min_w_0()
                            .when(mono_value, |d| d.font_family(mono()))
                            .text_color(Theme::text())
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(shown),
                    )
                    .when_some(copy_id, |d, id| {
                        d.child(
                            Button::new(id)
                                .xsmall()
                                .ghost()
                                .icon(Icon::empty().path(AppIcon::Copy.path()))
                                .tooltip(t("fabric_studio.inspector.copy_tooltip"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(
                                        copy_value.clone(),
                                        "fabric_studio.notices.copied",
                                        cx,
                                    )
                                })),
                        )
                    }),
            )
    }

    fn item_name(&self, key: &ResourceKey) -> String {
        self.state
            .item(key)
            .map(|i| i.display_name.clone())
            .or_else(|| self.state.run_item_name(key))
            .unwrap_or_else(|| key.item_id.clone())
    }
}

impl Render for FabricStudioView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_account_select(window, cx);
        self.compute_pending_diff(cx);
        self.sync_pickers(window, cx);
        self.sync_columns(window, cx);
        self.sync_access(window, cx);
        self.list_focused = self.focus_handle.is_focused(window);
        let main: AnyElement = match (&self.state.inventory, self.state.section) {
            (Load::NotLoaded, Section::Inventory) => self.render_not_loaded(cx),
            (Load::Loading, _) => self.render_center_state(
                AppIcon::Loading,
                t("fabric_studio.states.loading_title"),
                t("fabric_studio.states.loading_body"),
                None,
            ),
            (Load::Failed(f), _) => self.render_failure(f, RetryTarget::Inventory, cx),
            (_, Section::Inventory) => match self.state.inventory.ready() {
                Some(inv) => self.render_inventory(inv, cx),
                None => self.render_not_loaded(cx),
            },
            (Load::NotLoaded, Section::Definition | Section::Lineage | Section::Access) => {
                self.render_not_loaded(cx)
            }
            (_, Section::Definition) => self.render_definition(cx),
            (_, Section::Drift) => self.render_drift(cx),
            (_, Section::Snapshots) => self.render_snapshots(cx),
            (_, Section::Runs) => self.render_runs(cx),
            (Load::Ready(_), Section::Lineage) if self.columns.on => self.render_columns(cx),
            (_, Section::Lineage) => self.render_lineage(cx),
            (_, Section::Health) => self.render_health(cx),
            (_, Section::Access) => self.render_access(window, cx),
            (_, Section::Environments) => self.render_environments(cx),
            (_, section) => self.render_panel(section, window, cx),
        };
        div()
            .id("fabric-studio-workbench")
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_action(cx.listener(Self::on_select_next))
            .on_action(cx.listener(Self::on_select_previous))
            .on_action(cx.listener(Self::on_open_selected))
            .on_action(cx.listener(Self::on_focus_filter))
            .on_action(cx.listener(Self::on_go_back))
            .on_action(cx.listener(Self::on_close_row))
            .on_action(cx.listener(Self::on_move_left))
            .on_action(cx.listener(Self::on_move_right))
            .on_action(cx.listener(Self::on_copy_part))
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .text_color(Theme::text())
            .font_family(Theme::font_family())
            .text_size(px(Theme::font_size()))
            .line_height(px(Theme::line_height()))
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_row()
                    .child(self.render_nav_rail(cx))
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            // Records the section width so Lineage can
                            // switch to side-by-side columns; paints nothing.
                            .child({
                                let width = self.content_width.clone();
                                canvas(
                                    move |bounds, window, _cx| {
                                        let w = f32::from(bounds.size.width);
                                        // Repaint when a layout breakpoint is
                                        // crossed (Lineage split, Job type).
                                        let crossed = [LINEAGE_SPLIT_WIDTH, RUNS_JOB_TYPE_WIDTH]
                                            .into_iter()
                                            .map(Theme::scaled)
                                            .any(|at| (width.get() >= at) != (w >= at));
                                        if crossed {
                                            window.refresh();
                                        }
                                        width.set(w);
                                    },
                                    |_, _, _, _| {},
                                )
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                            })
                            .children(self.render_banners(cx))
                            .child(div().flex_1().min_h_0().flex().flex_col().child(main)),
                    ),
            )
    }
}

// ---- labels ----------------------------------------------------------------------

/// Display text for the rail's section shortcut (Alt+1…Alt+9; Option+1…
/// on macOS), in the app's plain-text hint style.
/// Formatted once: the keystroke formatter interns its key names.
fn section_shortcut(digit: usize) -> &'static str {
    static HINTS: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    HINTS
        .get_or_init(|| {
            (1..=9)
                .filter_map(|n| char::from_digit(n, 10))
                .map(|digit| {
                    crate::keybindings::KeyStroke {
                        key: digit,
                        modifiers: crate::keybindings::Modifiers {
                            option: true,
                            ..crate::keybindings::Modifiers::none()
                        },
                    }
                    .display_string()
                })
                .collect()
        })
        .get(digit - 1)
        .map_or("", String::as_str)
}

/// Border colour of a list row: the 1px accent focus ring on the keyboard
/// selection while the list has focus, transparent otherwise so rows never
/// shift when it appears.
fn focus_ring(on: bool) -> Hsla {
    if on {
        Theme::accent()
    } else {
        gpui::transparent_black()
    }
}

/// Display text for the Back shortcut (Alt+Left; Option+Left on macOS).
fn back_shortcut() -> &'static str {
    static HINT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HINT.get_or_init(|| {
        crate::keybindings::KeyStroke {
            key: '\u{F702}',
            modifiers: crate::keybindings::Modifiers {
                option: true,
                ..crate::keybindings::Modifiers::none()
            },
        }
        .display_string()
    })
}

/// Fabric's display name for an item type; unknown types show their REST
/// name. Exports keep REST names.
fn item_type_label(item_type: &ItemType) -> String {
    match state::item_type_key(item_type) {
        Some(key) => t(key),
        None => item_type.api_name().to_string(),
    }
}

/// A section's primary action: amber when it can run, a dim outline when
/// disabled so it never reads as a pressed toggle.
fn primary_button(button: Button, disabled: bool) -> Button {
    if disabled {
        button.outline().disabled(true)
    } else {
        button.primary()
    }
}

/// One of several choices, or a filter: filled while chosen. A selected
/// outline button has dark text on a dark fill in the light themes.
fn chosen_button(button: Button, chosen: bool) -> Button {
    if chosen {
        button.primary()
    } else {
        button.outline()
    }
}

/// The toolbar's only data-source mark: sample data is never mistaken
/// for a real tenant. The full source line lives in the status bar.
fn sample_data_tag() -> gpui::Stateful<Div> {
    div()
        .id("fabric-sample-tag")
        .flex()
        .flex_row()
        .flex_none()
        .items_center()
        .gap(s(4.0))
        .text_color(Theme::text_dim())
        .child(icon(AppIcon::Info, Theme::text_dim()))
        .child(t("fabric_studio.toolbar.sample_data_badge"))
        .tooltip(|window, cx| {
            Tooltip::new(t("fabric_studio.toolbar.sample_data_tooltip")).build(window, cx)
        })
}

/// Short muted reason shown beside a disabled action.
fn disabled_reason(text: String) -> Div {
    div()
        .flex_none()
        .text_size(px(Theme::font_size_ratio(0.88)))
        .text_color(Theme::text_dim())
        .child(text)
}

/// One label for both sample-tenant buttons (toolbar and empty state).
fn open_sample_label() -> String {
    t("fabric_studio.states.explore_sample_button")
}

/// Search placeholder shared by the header item pickers.
fn item_search_placeholder() -> String {
    t("fabric_studio.header.item_search_placeholder")
}

fn env_label(env: Environment) -> String {
    t(match env {
        Environment::Dev => "fabric_studio.inventory.env_dev",
        Environment::Test => "fabric_studio.inventory.env_test",
        Environment::Prod => "fabric_studio.inventory.env_prod",
    })
}

/// The environment SQLLY read for a workspace, as plain unbordered text:
/// muted for Dev and Test; Prod in the app's production colour (the one
/// connection environments use) and semibold, so it is never missed.
fn env_tag(env: Environment) -> Div {
    let prod = env == Environment::Prod;
    div()
        .flex_none()
        .whitespace_nowrap()
        .font_weight(if prod {
            FontWeight::SEMIBOLD
        } else {
            FontWeight::NORMAL
        })
        .text_color(if prod {
            crate::notebook::connection::environment_color(
                sqlly_core::ConnectionEnvironment::Production,
            )
        } else {
            Theme::text_dim()
        })
        .child(env_label(env))
}

/// "Name · Env": the one way a workspace and its environment are shown.
/// The name ellipsizes; the environment right after it never does.
fn workspace_label(name: String, env: Option<Environment>) -> Div {
    div()
        .flex()
        .flex_row()
        .items_center()
        .gap(s(4.0))
        .min_w_0()
        .child(
            div()
                .min_w_0()
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
                .text_color(Theme::text())
                .child(name),
        )
        .when_some(env, |d, env| {
            d.child(
                div()
                    .flex_none()
                    .font_weight(FontWeight::NORMAL)
                    .text_color(Theme::text_dim())
                    .child("\u{00b7}"),
            )
            .child(env_tag(env))
        })
}

/// Background of a selectable list row: the accent selection tint when
/// selected (a little stronger under the pointer), the hover fill otherwise,
/// so selection never looks like hover.
fn selectable_row<E: Styled + InteractiveElement>(row: E, selected: bool) -> E {
    if selected {
        row.bg(Theme::selection_fill())
            .hover(|st| st.bg(Theme::selection_hover_fill()))
    } else {
        row.hover(|st| st.bg(Theme::row_hover()))
    }
}

/// Workspace name with its environment, as one plain string (picker groups).
fn workspace_title(ws: &Workspace) -> String {
    match workspace_heading(ws) {
        (name, Some(env)) => format!("{name} \u{00b7} {}", env_label(env)),
        (name, None) => name,
    }
}

/// "Workspace: Sales · Dev" line naming what a workspace-scoped section
/// shows.
fn workspace_scope(workspaces: &[&Workspace]) -> Div {
    let mut row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(s(6.0))
        .text_color(Theme::text_dim());
    if workspaces.is_empty() {
        return row;
    }
    row = row.child(t(if workspaces.len() == 1 {
        "fabric_studio.header.workspace_label"
    } else {
        "fabric_studio.header.workspaces_label"
    }));
    // Dev and Prod copies of one workspace read "Sales · Dev, Prod"; distinct
    // workspaces sit apart with space, never a comma after an environment.
    row = row.gap_x(s(14.0));
    for (name, envs) in state::scope_groups(workspaces) {
        let mut envs = envs.into_iter();
        let mut group = div()
            .flex()
            .flex_row()
            .items_center()
            .min_w_0()
            .child(workspace_label(name, envs.next()));
        for env in envs {
            group = group
                .child(div().flex_none().text_color(Theme::text_dim()).child(","))
                .child(div().flex_none().ml(s(4.0)).child(env_tag(env)));
        }
        row = row.child(group);
    }
    row
}

fn source_label(source: FactSource) -> String {
    t(match source {
        FactSource::FabricRest => "fabric_studio.sources.fabric_rest",
        FactSource::SqlEndpoint => "fabric_studio.sources.sql_endpoint",
        FactSource::DeltaLog => "fabric_studio.sources.delta_log",
        FactSource::OneLake => "fabric_studio.sources.onelake",
        FactSource::SampleData => "fabric_studio.sources.sample_data",
    })
}

/// Height of the chips, selects, buttons and segmented track in the Schema
/// drift and Snapshots headers, in rems: gpui-component's small control.
const CONTROL_REMS: f32 = 1.5;
/// Widest the Schema drift and Snapshots bodies grow, in unscaled pixels.
const SECTION_MAX_WIDTH: f32 = 980.0;
/// A gpui-component glyph at inline size.
fn glyph(name: IconName, color: Hsla) -> Icon {
    Icon::new(name)
        .size(px(Theme::inline_icon_size()))
        .text_color(color)
}

const CODE_OPEN: char = '\u{E000}';
const CODE_CLOSE: char = '\u{E001}';

/// Marks an identifier, type or value for the code font in [`code_text`].
fn code(s: &str) -> String {
    format!("{CODE_OPEN}{s}{CODE_CLOSE}")
}

/// Strips [`code`] markers: the plain text and the byte ranges they wrapped.
fn split_code_spans(marked: &str) -> (String, Vec<std::ops::Range<usize>>) {
    let mut text = String::with_capacity(marked.len());
    let mut spans = Vec::new();
    let mut open = None;
    for ch in marked.chars() {
        match ch {
            CODE_OPEN => open = Some(text.len()),
            CODE_CLOSE => {
                if let Some(start) = open.take()
                    && start < text.len()
                {
                    spans.push(start..text.len());
                }
            }
            _ => text.push(ch),
        }
    }
    (text, spans)
}

/// A sentence whose [`code`] spans are set in the code font; it wraps like
/// any other text.
fn code_text(marked: String) -> gpui::StyledText {
    let (text, spans) = split_code_spans(&marked);
    let family = mono();
    gpui::StyledText::new(text)
        .with_highlights(
            spans
                .iter()
                .map(|r| (r.clone(), gpui::HighlightStyle::default())),
        )
        .with_font_family_overrides(spans.into_iter().map(|r| (r, family.clone())))
}

/// A failed request in one sentence of the product's words, for the
/// `{message}` slot of another line ("Items not readable: …"). Never the
/// error's own English `Display`.
fn api_error_line(e: &ApiError) -> String {
    match e {
        ApiError::Throttled {
            retry_after_secs: Some(sec),
            ..
        } => tf(
            "fabric_studio.errors.inline_throttled_seconds",
            &[("seconds", &sec.to_string())],
        ),
        ApiError::Throttled { .. } => t("fabric_studio.errors.inline_throttled"),
        ApiError::Unsupported { message, .. } => tf(
            "fabric_studio.errors.inline_unsupported",
            &[("message", message.as_str())],
        ),
        ApiError::Http {
            status, message, ..
        } => tf(
            "fabric_studio.errors.inline_http",
            &[
                ("status", status.to_string().as_str()),
                ("message", message.as_str()),
            ],
        ),
        ApiError::Transport(m) => tf(
            "fabric_studio.errors.inline_network",
            &[("message", m.as_str())],
        ),
        ApiError::InvalidResponse(m) => tf(
            "fabric_studio.errors.inline_invalid_response",
            &[("message", m.as_str())],
        ),
        ApiError::OperationFailed { message } => tf(
            "fabric_studio.errors.inline_operation_failed",
            &[("message", message.as_str())],
        ),
        ApiError::NotSent { message } => tf(
            "fabric_studio.errors.inline_not_sent",
            &[("message", message.as_str())],
        ),
        // The error state's body is a whole sentence for these.
        ApiError::Unauthorized { .. }
        | ApiError::Forbidden { .. }
        | ApiError::NotFound { .. }
        | ApiError::UntrustedUrl(_)
        | ApiError::OperationPending { .. } => failure_text(&Failure::Api(e.clone())).1,
    }
}

/// [`api_error_line`] for any failure of a live read.
fn failure_line(f: &Failure) -> String {
    match f {
        Failure::Api(e) => api_error_line(e),
        other => failure_text(other).1,
    }
}

/// (title, body) for a failure, in the product's words.
fn failure_text(f: &Failure) -> (String, String) {
    match f {
        Failure::SignInRequired => (
            t("fabric_studio.errors.sign_in_title"),
            t("fabric_studio.errors.sign_in_body"),
        ),
        Failure::AccountNotRegistered => (
            t("fabric_studio.errors.no_account_title"),
            t("fabric_studio.errors.no_account_body"),
        ),
        Failure::Token(msg) => (
            t("fabric_studio.errors.token_title"),
            tf(
                "fabric_studio.errors.token_body",
                &[("message", msg.as_str())],
            ),
        ),
        Failure::NotSupported => (
            t("fabric_studio.errors.not_supported_title"),
            t("fabric_studio.errors.not_supported_body"),
        ),
        Failure::NotAvailableLive => (
            t("fabric_studio.errors.not_live_title"),
            t("fabric_studio.errors.not_live_body"),
        ),
        Failure::Api(e) => match e {
            ApiError::Unauthorized { .. } => (
                t("fabric_studio.errors.unauthorized_title"),
                t("fabric_studio.errors.unauthorized_body"),
            ),
            // The service message and request ID follow, muted, under the
            // body (see `render_failure`).
            ApiError::Forbidden { .. } => (
                t("fabric_studio.errors.forbidden_title"),
                t("fabric_studio.errors.forbidden_body"),
            ),
            ApiError::NotFound { .. } => (
                t("fabric_studio.errors.not_found_title"),
                t("fabric_studio.errors.not_found_body"),
            ),
            ApiError::Throttled {
                retry_after_secs, ..
            } => (
                t("fabric_studio.errors.throttled_title"),
                match retry_after_secs {
                    Some(sec) => tf(
                        "fabric_studio.errors.throttled_body",
                        &[("seconds", &sec.to_string())],
                    ),
                    None => t("fabric_studio.errors.throttled_body_no_hint"),
                },
            ),
            ApiError::Unsupported { message, .. } => (
                t("fabric_studio.errors.not_supported_title"),
                tf(
                    "fabric_studio.errors.service_message",
                    &[("message", message.as_str())],
                ),
            ),
            ApiError::Http {
                status, message, ..
            } => (
                tf(
                    "fabric_studio.errors.http_title",
                    &[("status", &status.to_string())],
                ),
                tf(
                    "fabric_studio.errors.service_message",
                    &[("message", message.as_str())],
                ),
            ),
            ApiError::Transport(m) => (
                t("fabric_studio.errors.network_title"),
                tf(
                    "fabric_studio.errors.service_message",
                    &[("message", m.as_str())],
                ),
            ),
            ApiError::InvalidResponse(m) => (
                t("fabric_studio.errors.invalid_response_title"),
                tf(
                    "fabric_studio.errors.service_message",
                    &[("message", m.as_str())],
                ),
            ),
            ApiError::UntrustedUrl(u) => (
                t("fabric_studio.errors.untrusted_url_title"),
                tf(
                    "fabric_studio.errors.untrusted_url_body",
                    &[("url", u.as_str())],
                ),
            ),
            ApiError::OperationFailed { message } => (
                t("fabric_studio.errors.operation_failed_title"),
                tf(
                    "fabric_studio.errors.service_message",
                    &[("message", message.as_str())],
                ),
            ),
            ApiError::NotSent { message } => (
                t("fabric_studio.errors.not_sent_title"),
                tf(
                    "fabric_studio.errors.service_message",
                    &[("message", message.as_str())],
                ),
            ),
            ApiError::OperationPending { operation_id } => (
                t("fabric_studio.errors.operation_pending_title"),
                tf(
                    "fabric_studio.errors.operation_pending_body",
                    &[("operation_id", operation_id.as_deref().unwrap_or("-"))],
                ),
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_read_is_named_in_the_product_s_words_not_the_error_s_own() {
        let forbidden = ApiError::Forbidden {
            message: "Caller lacks Viewer on the workspace".into(),
            request_id: Some("req-1".into()),
        };
        let line = api_error_line(&forbidden);
        assert_eq!(line, t("fabric_studio.errors.forbidden_body"));
        assert_ne!(line, forbidden.to_string(), "not the error's Display");

        let throttled = ApiError::Throttled {
            retry_after_secs: Some(7),
            message: String::new(),
        };
        assert_eq!(
            api_error_line(&throttled),
            tf(
                "fabric_studio.errors.inline_throttled_seconds",
                &[("seconds", "7")]
            )
        );
        let no_hint = ApiError::Throttled {
            retry_after_secs: None,
            message: String::new(),
        };
        assert_eq!(
            api_error_line(&no_hint),
            t("fabric_studio.errors.inline_throttled")
        );

        // What only the service can say is kept, inside a whole sentence.
        let http = ApiError::Http {
            status: 500,
            error_code: None,
            message: "backend unavailable".into(),
            request_id: None,
        };
        let line = api_error_line(&http);
        assert!(
            line.contains("500") && line.contains("backend unavailable"),
            "{line}"
        );
        for (error, said) in [
            (ApiError::Transport("dns failure".into()), "dns failure"),
            (ApiError::InvalidResponse("not JSON".into()), "not JSON"),
            (
                ApiError::OperationFailed {
                    message: "deploy failed".into(),
                },
                "deploy failed",
            ),
            (
                ApiError::Unsupported {
                    error_code: "OperationNotSupportedForItem".into(),
                    message: "no definition".into(),
                },
                "no definition",
            ),
        ] {
            let line = api_error_line(&error);
            assert!(line.contains(said), "{line}");
            assert!(line.len() > said.len() + 5, "a sentence around it: {line}");
        }
        // Every failure of a live read has a line.
        assert_eq!(
            failure_line(&Failure::SignInRequired),
            t("fabric_studio.errors.sign_in_body")
        );
        assert_eq!(
            failure_line(&Failure::Api(forbidden)),
            t("fabric_studio.errors.forbidden_body")
        );
    }

    #[test]
    fn code_markers_become_font_spans() {
        let marked = format!("{} is {} in Delta", code("Total"), code("décimal(18,2)"));
        let (text, spans) = split_code_spans(&marked);
        assert_eq!(text, "Total is décimal(18,2) in Delta");
        let words: Vec<&str> = spans.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(words, vec!["Total", "décimal(18,2)"]);
        // Unmarked and empty spans add nothing.
        assert_eq!(split_code_spans("plain"), ("plain".to_string(), Vec::new()));
        assert!(split_code_spans(&code("")).1.is_empty());
    }
}
