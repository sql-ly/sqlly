//! Extent X-ray tool tab (KST-014/015, read-only): how one Kusto table's
//! data is split into extents. Sends `.show table T details` once when the
//! tab opens and `.show table T extents` (newest 1,000) only when the user
//! presses Load extents; never polls and never sends anything else.
//!
//! Layout per the Kusto Studio brief §10: summary line, size histogram and
//! age bands (muted ink bars, accent only for the selected bar, each with a
//! text summary), health checks with editable thresholds, snapshot
//! compare, and a `sqlly-datatable` grid of extents under a `PaneDivider`.

mod chart;
mod errors;
mod format;
mod grid;
mod labels;
pub mod model;
pub mod run;
pub mod store;

#[cfg(all(debug_assertions, not(test)))]
mod demo;
#[cfg(any(test, debug_assertions))]
pub mod fixture;
#[cfg(test)]
mod tests;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{
    AnyElement, ClipboardItem, Context, Div, Entity, FocusHandle, Hsla, KeyDownEvent, MouseButton,
    MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render, ScrollHandle, SharedString, Window, div,
    px, relative,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_component::{Icon, IconName};
use sqlly_core::{ConnectionProfile, DisplayMessage};
use sqlly_datatable::{CellValue as GridCell, Column, ColumnKind, GridData, SqllyDataTable};
use sqlly_services::QueryExecutor;
use tokio_util::sync::CancellationToken;

use crate::localization;
use crate::pane_divider::{CollapseDirection, PaneDivider};
use crate::theme::Theme;
use crate::tooltip::AppTooltip as _;

use model::{
    AgeBand, BarSelection, CompareChoice, Coverage, Distribution, EXTENT_CAP, Evidence, Extent,
    FetchError, Finding, Metric, MetricDelta, MetricUnit, RuleId, Severity, Snapshot, SnapshotKey,
    TableDetails, ThresholdField, Thresholds,
};

use chart::chart_card;
use format::*;
use grid::*;
use labels::*;

const MIN_GRID: f32 = 120.0;
/// Reloads the extent list while the X-ray has focus (F5, the app's Run key,
/// refreshes the table details).
const RELOAD_EXTENTS_KEY: &str = "Shift+F5";
const MAX_GRID: f32 = 900.0;

/// One fetch's lifecycle.
#[derive(Clone, Debug, PartialEq)]
enum Load<T> {
    Idle,
    Loading,
    Ready(T),
    Error(FetchError),
    NotConnected,
}

#[derive(Clone, Debug, PartialEq)]
struct ExtentList {
    extents: Vec<Extent>,
    /// Rows past the cap arrived and were dropped client-side.
    truncated: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Request {
    Details,
    Extents,
}

/// Cancels the request it belongs to when dropped: replaced by a newer
/// request, or released with the tab. The fetch then cancels the command
/// on the cluster instead of letting it run to completion for nobody.
struct CancelOnDrop(CancellationToken);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

/// Everything the render path shows that is computed from the loaded data:
/// built once when the data, the thresholds, the selection or the saved
/// snapshots change, never per frame.
struct Derived {
    coverage: Coverage,
    sizes: Distribution,
    ages: Distribution,
    findings: Vec<Finding>,
    /// Extents in the selected bar.
    selected_count: usize,
    /// The table as it is now, in snapshot form, for the compare table.
    current: Snapshot,
    /// Compare menu items: (snapshot id, label).
    saved_menu: Vec<(String, String)>,
}

/// What the tab asks of the app.
pub enum ExtentXrayEvent {
    /// Open these commands in a new query tab on the X-ray's connection.
    OpenInNewTab(String),
}

impl gpui::EventEmitter<ExtentXrayEvent> for ExtentXrayView {}

pub struct ExtentXrayView {
    executor: Arc<dyn QueryExecutor>,
    profile: Option<ConnectionProfile>,
    key: SnapshotKey,
    details: Load<TableDetails>,
    extents: Load<ExtentList>,
    /// Ages are measured from when the extents arrived, so the bands do not
    /// shift while the tab stays open.
    loaded_at: DateTime<Utc>,
    thresholds: Thresholds,
    threshold_inputs: Vec<(ThresholdField, Entity<InputState>)>,
    /// Threshold fields whose text is not a usable number (the rule keeps
    /// its last good value).
    threshold_errors: Vec<ThresholdField>,
    selection: Option<BarSelection>,
    /// One grid per bar selection (`None` is the whole list), kept until
    /// the extents change: clearing a filter returns to the grid the user
    /// sorted and sized, not a rebuilt one.
    grids: Vec<(Option<BarSelection>, Entity<SqllyDataTable>)>,
    derived: Option<Derived>,
    derived_stale: bool,
    /// The in-flight request of each kind (details, extents).
    cancel: [Option<CancelOnDrop>; 2],
    grid_height: f32,
    grid_collapsed: bool,
    drag: Option<(f32, f32)>,
    store: store::SnapshotStore,
    /// This table's saved snapshots only (readable ones, any order).
    snapshots: Vec<Snapshot>,
    compare_to: Option<String>,
    note: Option<(bool, DisplayMessage)>,
    generation: [u64; 2],
    focus: FocusHandle,
    /// Keyboard focus for each chart bar (Enter or Space filters the grid).
    bar_focus: Vec<(BarSelection, FocusHandle)>,
    /// A long server message is shown in full (details, extents).
    server_expanded: [bool; 2],
    /// The upper (scrolling) area; only tracked for `SQLLY_DEBUG_SCROLL_TO`.
    upper_scroll: ScrollHandle,
    #[cfg(all(debug_assertions, not(test)))]
    demo: bool,
}

impl ExtentXrayView {
    pub fn new(
        executor: Arc<dyn QueryExecutor>,
        profile: Option<ConnectionProfile>,
        database: String,
        table: String,
        cx: &mut Context<Self>,
    ) -> Self {
        let store = store::SnapshotStore::default_store();
        Self::with_store(executor, profile, database, table, store, cx)
    }

    /// [`Self::new`] over a given snapshot store (tests use a temp file).
    fn with_store(
        executor: Arc<dyn QueryExecutor>,
        profile: Option<ConnectionProfile>,
        database: String,
        table: String,
        store: store::SnapshotStore,
        cx: &mut Context<Self>,
    ) -> Self {
        let key = SnapshotKey {
            connection_id: profile
                .as_ref()
                .map(|p| p.id.0.to_string())
                .unwrap_or_default(),
            database,
            table,
        };
        let mut view = Self {
            executor,
            profile,
            key,
            details: Load::Idle,
            extents: Load::Idle,
            loaded_at: Utc::now(),
            thresholds: Thresholds::default(),
            threshold_inputs: Vec::new(),
            threshold_errors: Vec::new(),
            selection: None,
            grids: Vec::new(),
            derived: None,
            derived_stale: true,
            cancel: [None, None],
            grid_height: 220.0,
            grid_collapsed: false,
            drag: None,
            store,
            snapshots: Vec::new(),
            compare_to: None,
            note: None,
            generation: [0; 2],
            focus: cx.focus_handle(),
            bar_focus: (0..model::SIZE_BUCKETS)
                .map(BarSelection::Size)
                .chain(AgeBand::ALL.iter().copied().map(BarSelection::Age))
                .map(|bar| (bar, cx.focus_handle().tab_stop(true)))
                .collect(),
            server_expanded: [false; 2],
            upper_scroll: ScrollHandle::new(),
            #[cfg(all(debug_assertions, not(test)))]
            demo: demo::enabled(),
        };
        view.load_snapshots(cx);
        view.request(Request::Details, cx);
        #[cfg(all(debug_assertions, not(test)))]
        if view.demo {
            view.request(Request::Extents, cx);
        }
        view
    }

    /// Read this table's snapshots off the UI thread.
    fn load_snapshots(&mut self, cx: &mut Context<Self>) {
        let key = self.key.clone();
        let store = self.store.clone();
        let load = cx.background_spawn(async move { store.load_for(&key) });
        cx.spawn(async move |this, cx| {
            let loaded = load.await;
            let _ = this.update(cx, |this, cx| {
                match loaded {
                    Ok(snapshots) => this.snapshots = snapshots,
                    Err(error) => this.note = Some((true, error)),
                }
                this.derived_stale = true;
                cx.notify();
            });
        })
        .detach();
    }

    /// Whether the X-ray can open for `profile` (a Kusto connection; debug
    /// builds also allow the screenshot fixture).
    pub fn available_for(profile: Option<&ConnectionProfile>) -> bool {
        #[cfg(all(debug_assertions, not(test)))]
        if demo::enabled() {
            return true;
        }
        profile.is_some_and(|p| p.database_type.is_kql())
    }

    /// Debug screenshot fixture: the table the palette opens without a
    /// cluster.
    #[cfg(all(debug_assertions, not(test)))]
    pub fn demo_target() -> Option<(String, String)> {
        demo::enabled().then(|| (demo::DATABASE.to_string(), demo::TABLE.to_string()))
    }

    pub fn targets(&self, connection_id: &str, database: &str, table: &str) -> bool {
        self.key.connection_id == connection_id
            && self.key.database == database
            && self.key.table == table
    }

    // ---- fetching ----------------------------------------------------------

    fn is_loading(&self, request: Request) -> bool {
        match request {
            Request::Details => matches!(self.details, Load::Loading),
            Request::Extents => matches!(self.extents, Load::Loading),
        }
    }

    /// Send `request`, unless the same one is already on its way: a held
    /// F5 (key repeat) must not queue one server command per repeat.
    fn request(&mut self, request: Request, cx: &mut Context<Self>) {
        if self.is_loading(request) {
            return;
        }
        let slot = request as usize;
        // Dropping the previous guard cancels whatever it still tracks.
        self.cancel[slot] = None;
        self.generation[slot] += 1;
        let generation = self.generation[slot];
        self.set_loading(request);
        let command = match request {
            Request::Details => model::details_command(&self.key.table),
            Request::Extents => model::extents_command(&self.key.table),
        };
        #[cfg(all(debug_assertions, not(test)))]
        if self.demo {
            let result = demo::fetch(request == Request::Extents);
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(250))
                    .await;
                let _ = this.update(cx, |this, cx| this.apply(request, generation, result, cx));
            })
            .detach();
            cx.notify();
            return;
        }
        let Some(profile) = self.profile.clone() else {
            match request {
                Request::Details => self.details = Load::NotConnected,
                Request::Extents => self.extents = Load::NotConnected,
            }
            cx.notify();
            return;
        };
        let mut profile = profile;
        if !self.key.database.is_empty() {
            profile.database = Some(self.key.database.clone());
        }
        let executor = self.executor.clone();
        let cancel = CancellationToken::new();
        self.cancel[slot] = Some(CancelOnDrop(cancel.clone()));
        let task = crate::tokio_handle().spawn(run::fetch(executor, profile, command, cancel));
        cx.spawn(async move |this, cx| {
            let result = task
                .await
                .unwrap_or_else(|e| Err(FetchError::Failed(e.to_string())));
            let _ = this.update(cx, |this, cx| this.apply(request, generation, result, cx));
        })
        .detach();
        cx.notify();
    }

    fn set_loading(&mut self, request: Request) {
        self.server_expanded[request as usize] = false;
        match request {
            Request::Details => self.details = Load::Loading,
            Request::Extents => {
                self.extents = Load::Loading;
                self.selection = None;
                self.grids.clear();
            }
        }
        self.derived_stale = true;
    }

    fn apply(
        &mut self,
        request: Request,
        generation: u64,
        result: Result<run::Fetched, FetchError>,
        cx: &mut Context<Self>,
    ) {
        if self.generation[request as usize] != generation {
            return;
        }
        self.cancel[request as usize] = None;
        self.derived_stale = true;
        match (request, result) {
            (Request::Details, Ok(fetched)) => {
                self.details =
                    Load::Ready(model::parse_details(&fetched.table).unwrap_or_default());
            }
            (Request::Extents, Ok(fetched)) => {
                self.loaded_at = Utc::now();
                self.extents = Load::Ready(ExtentList {
                    extents: model::parse_extents(&fetched.table),
                    truncated: fetched.truncated,
                });
                self.grids.clear();
            }
            (Request::Details, Err(error)) => self.details = Load::Error(error),
            (Request::Extents, Err(error)) => self.extents = Load::Error(error),
        }
        cx.notify();
    }

    fn details_ready(&self) -> Option<&TableDetails> {
        match &self.details {
            Load::Ready(d) => Some(d),
            _ => None,
        }
    }

    fn extents_ready(&self) -> Option<&ExtentList> {
        match &self.extents {
            Load::Ready(list) => Some(list),
            _ => None,
        }
    }

    // ---- snapshots ---------------------------------------------------------

    fn current_snapshot(&self, id: String, saved_at_ms: i64) -> Snapshot {
        model::build_snapshot(
            &self.key,
            id,
            saved_at_ms,
            self.details_ready(),
            self.extents_ready().map(|l| l.extents.as_slice()),
            &self.thresholds,
        )
    }

    fn save_snapshot(&mut self, cx: &mut Context<Self>) {
        let snapshot = self.current_snapshot(
            uuid::Uuid::new_v4().to_string(),
            Utc::now().timestamp_millis(),
        );
        let store = self.store.clone();
        let save = cx.background_spawn(async move { store.save(snapshot) });
        cx.spawn(async move |this, cx| {
            let saved = save.await;
            let _ = this.update(cx, |this, cx| {
                match saved {
                    Ok(snapshots) => {
                        this.snapshots = snapshots;
                        this.note = Some((
                            false,
                            localization::deferred_text("extent_xray.snapshot.saved_note"),
                        ));
                    }
                    Err(error) => this.note = Some((true, error)),
                }
                this.derived_stale = true;
                cx.notify();
            });
        })
        .detach();
    }

    // ---- derived -----------------------------------------------------------

    /// Rebuild [`Derived`] when something it is computed from changed.
    fn ensure_derived(&mut self) {
        if !self.derived_stale && self.derived.is_some() {
            return;
        }
        self.derived_stale = false;
        let now = self.loaded_at;
        let details = self.details_ready();
        let (extents, truncated): (&[Extent], bool) = match self.extents_ready() {
            Some(list) => (&list.extents, list.truncated),
            None => (&[], false),
        };
        let total = details.and_then(|d| d.total_extents);
        let coverage = match model::coverage(extents.len(), total) {
            Coverage::Complete if truncated => Coverage::CappedUnknownTotal {
                shown: extents.len(),
            },
            c => c,
        };
        let complete = model::is_complete(extents.len(), total, truncated);
        let selection = self.selection;
        let derived = Derived {
            coverage,
            sizes: model::size_histogram(extents),
            ages: model::age_bands(extents, now),
            findings: model::run_rules(extents, details, &self.thresholds, now, complete),
            selected_count: selection.map_or(0, |bar| {
                extents.iter().filter(|e| bar.matches(e, now)).count()
            }),
            current: self.current_snapshot(String::new(), 0),
            saved_menu: model::snapshots_for(&self.snapshots, &self.key)
                .into_iter()
                .map(|s| (s.id.clone(), snapshot_menu_label(s)))
                .collect(),
        };
        self.derived = Some(derived);
    }

    // ---- thresholds --------------------------------------------------------

    fn ensure_inputs(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.threshold_inputs.is_empty() {
            return;
        }
        for field in ThresholdField::ALL {
            let value = trim_number(self.thresholds.get(field));
            let input = cx.new(|cx| InputState::new(window, cx));
            input.update(cx, |state, cx| state.set_value(value, window, cx));
            cx.subscribe(&input, move |this, state, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let text = state.read(cx).value().to_string();
                    let ok = this.thresholds.set_from_text(field, &text);
                    this.threshold_errors.retain(|f| *f != field);
                    if !ok {
                        this.threshold_errors.push(field);
                    }
                    this.derived_stale = true;
                    cx.notify();
                }
            })
            .detach();
            self.threshold_inputs.push((field, input));
        }
    }

    /// Put every threshold back to its default, inputs included.
    fn reset_thresholds(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.thresholds = Thresholds::default();
        self.threshold_errors.clear();
        for (field, input) in &self.threshold_inputs {
            let value = trim_number(self.thresholds.get(*field));
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
        self.derived_stale = true;
        cx.notify();
    }

    /// The tab's two commands, as a script to run, adapt or share.
    pub fn commands_script(&self) -> String {
        format!(
            "{}\n\n{}",
            model::details_command(&self.key.table),
            model::extents_command(&self.key.table)
        )
    }

    /// The connection and database the tab inspects.
    pub fn connection(&self) -> (Option<&ConnectionProfile>, &str) {
        (self.profile.as_ref(), &self.key.database)
    }

    // ---- grid --------------------------------------------------------------

    /// The grid for the current selection, built the first time that
    /// selection is shown and kept (sort, widths, scroll) until the extents
    /// change.
    fn ensure_grid(&mut self, cx: &mut Context<Self>) -> Option<Entity<SqllyDataTable>> {
        let selection = self.selection;
        if let Some((_, grid)) = self.grids.iter().find(|(s, _)| *s == selection) {
            return Some(grid.clone());
        }
        let list = self.extents_ready()?;
        let now = self.loaded_at;
        let rows: Vec<Vec<GridCell>> = list
            .extents
            .iter()
            .filter(|e| selection.is_none_or(|s| s.matches(e, now)))
            .map(grid_row)
            .collect();
        let any_tags = list
            .extents
            .iter()
            .any(|e| e.tags.as_deref().is_some_and(|t| !t.trim().is_empty()));
        let data = GridData::new(grid_columns(any_tags), rows).ok()?;
        let view = SqllyDataTable::builder(data)
            .config(grid_config())
            .context_menu_visibility(crate::grid_bridge::grid_menu_tooltip_policy)
            .theme(crate::grid_bridge::build_grid_theme())
            .build(cx);
        let grid = cx.new(|_| view);
        self.grids.push((selection, grid.clone()));
        Some(grid)
    }

    fn set_selection(&mut self, selection: Option<BarSelection>, cx: &mut Context<Self>) {
        self.selection = selection;
        self.derived_stale = true;
        cx.notify();
    }

    fn select_bar(&mut self, bar: BarSelection, cx: &mut Context<Self>) {
        let next = (self.selection != Some(bar)).then_some(bar);
        self.set_selection(next, cx);
    }

    // ---- drag --------------------------------------------------------------

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some((start, size0)) = self.drag else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            self.drag = None;
            return;
        }
        let y = f32::from(event.position.y);
        self.grid_height = (size0 - (y - start)).clamp(MIN_GRID, MAX_GRID);
        cx.notify();
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.drag = None;
    }

    /// The cluster host the X-ray reads (`help.kusto.windows.net`): the
    /// profile's server.
    fn cluster_host(&self) -> Option<String> {
        let p = self.profile.as_ref()?;
        let host = sqlly_intel::kql::feedback::cluster_host(&p.server);
        (!host.is_empty()).then_some(host)
    }

    /// Debug builds: the fixture's stand-in cluster while
    /// `SQLLY_DEBUG_EXTENT_XRAY` answers instead of a cluster.
    fn demo_cluster(&self) -> Option<&'static str> {
        #[cfg(all(debug_assertions, not(test)))]
        if self.demo {
            return Some(demo::CLUSTER);
        }
        None
    }

    /// The header's subtitle: connection name, cluster, then
    /// `database.table`. The connection's name leads, so prod and staging
    /// X-rays of the same table never look alike; the cluster says which
    /// cluster that is (the tab never named it).
    fn target_label(&self) -> String {
        let (name, host) = header_identity(
            self.profile.as_ref().map(|p| p.name.as_str()),
            self.cluster_host(),
            self.demo_cluster(),
        );
        target_label(name, host.as_deref(), &self.key.database, &self.key.table)
    }

    // ---- render ------------------------------------------------------------

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let entity = cx.entity();
        let extents_loading = matches!(self.extents, Load::Loading);
        let details_loading = matches!(self.details, Load::Loading);
        let has_anything = self.details_ready().is_some() || self.extents_ready().is_some();
        let load_label = if self.extents_ready().is_some() {
            localization::text("extent_xray.toolbar.reload_extents_button")
        } else {
            localization::format(
                "extent_xray.toolbar.load_extents_button",
                &[("count", group_digits(EXTENT_CAP as u64))],
            )
        };
        // (id, the menu item that tells it apart)
        let saved: Vec<(String, String)> = self
            .derived
            .as_ref()
            .map(|d| d.saved_menu.clone())
            .unwrap_or_default();
        let compare_label =
            match model::compare_choice(&self.snapshots, &self.key, self.compare_to.as_deref()) {
                CompareChoice::Snapshot(s) => format_ms(s.saved_at_ms),
                CompareChoice::Off => localization::text("extent_xray.toolbar.compare_off_label"),
                CompareChoice::NoneSaved => {
                    localization::text("extent_xray.toolbar.compare_none_label")
                }
            };
        // Before the first load the extent fetch is the next step and gets
        // the outline; after it, both refreshes weigh the same.
        let extents_loaded = self.extents_ready().is_some();
        let selected = self.compare_to.clone();
        let no_snapshots = saved.is_empty();
        div()
            .flex()
            .flex_row()
            .items_center()
            .flex_none()
            .h(px(Theme::chrome_bar_height()))
            .px(px(s(12.0)))
            .gap(px(s(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(div().child(localization::text("extent_xray.toolbar.title")))
            .child({
                let target = self.target_label();
                div()
                    .id("extent-xray-target")
                    .min_w_0()
                    .truncate()
                    .font_family(Theme::editor_font_family())
                    .text_color(Theme::text_dim())
                    .app_tooltip_text(target.clone())
                    .child(target)
            })
            .when(self.demo_cluster().is_some(), |d| {
                d.child(
                    div()
                        .flex_none()
                        .px(px(s(6.0)))
                        .rounded(px(s(4.0)))
                        .border_1()
                        .border_color(Theme::border())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(localization::text("extent_xray.toolbar.demo_data_badge")),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("extent-xray-refresh")
                    .small()
                    .ghost()
                    .disabled(details_loading)
                    .label(localization::text(
                        "extent_xray.toolbar.refresh_details_button",
                    ))
                    .app_tooltip_text(localization::format(
                        "extent_xray.toolbar.refresh_details_tooltip",
                        &[(
                            "shortcut",
                            crate::keybindings::shortcut_hint("query.execute"),
                        )],
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.request(Request::Details, cx))),
            )
            .child({
                let load = Button::new("extent-xray-load")
                    .small()
                    .disabled(extents_loading)
                    .label(load_label)
                    .app_tooltip_text(localization::format(
                        "extent_xray.toolbar.load_extents_tooltip",
                        &[("shortcut", RELOAD_EXTENTS_KEY)],
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.request(Request::Extents, cx)));
                if extents_loaded {
                    load.ghost()
                } else {
                    load.outline()
                }
            })
            .child(
                Button::new("extent-xray-save")
                    .small()
                    .ghost()
                    .disabled(!has_anything)
                    .label(localization::text(
                        "extent_xray.toolbar.save_snapshot_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.save_snapshot(cx))),
            )
            .child(
                Button::new("extent-xray-open-tab")
                    .small()
                    .ghost()
                    .label(localization::text(
                        "extent_xray.toolbar.open_in_new_tab_button",
                    ))
                    .app_tooltip_text(localization::text(
                        "extent_xray.toolbar.open_in_new_tab_tooltip",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        cx.emit(ExtentXrayEvent::OpenInNewTab(this.commands_script()));
                    })),
            )
            // One control: what it does and what it compares with.
            .child(
                Button::new("extent-xray-compare")
                    .small()
                    .outline()
                    .disabled(no_snapshots)
                    .when(no_snapshots, |b| {
                        b.app_tooltip_text(localization::text(
                            "extent_xray.toolbar.compare_disabled_tooltip",
                        ))
                    })
                    .icon(IconName::ChevronDown)
                    .label(localization::format(
                        "extent_xray.toolbar.compare_button",
                        &[("snapshot", compare_label)],
                    ))
                    .dropdown_menu(move |menu, _, _| {
                        let none_entity = entity.clone();
                        let mut menu = menu.item(
                            PopupMenuItem::new(localization::text(
                                "extent_xray.toolbar.compare_menu_none",
                            ))
                            .checked(selected.is_none())
                            .on_click(move |_, _, app| {
                                none_entity.update(app, |v, cx| {
                                    v.compare_to = None;
                                    cx.notify();
                                });
                            }),
                        );
                        for (id, label) in saved.iter().cloned() {
                            let entity = entity.clone();
                            let checked = selected.as_deref() == Some(id.as_str());
                            menu = menu.item(PopupMenuItem::new(label).checked(checked).on_click(
                                move |_, _, app| {
                                    entity.update(app, |v, cx| {
                                        v.compare_to = Some(id.clone());
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                        menu
                    }),
            )
    }

    fn render_scope_note(&self) -> Div {
        let s = Theme::scaled;
        let mut row = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(12.0)))
            .text_size(px(Theme::font_size_ratio(0.9)))
            .text_color(Theme::text_dim())
            .child(with_mono_commands(
                localization::format(
                    "extent_xray.scope.read_only_commands_note",
                    &[("details", COMMAND_0), ("extents", COMMAND_1)],
                ),
                &[DETAILS_COMMAND_NAME, EXTENTS_COMMAND_NAME],
            ));
        if let Some((is_error, message)) = &self.note {
            row = row.child(
                div()
                    .text_color(if *is_error {
                        Theme::error()
                    } else {
                        Theme::text_dim()
                    })
                    .child(localization::message(message)),
            );
        }
        row
    }

    fn render_summary(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let details = match &self.details {
            Load::Idle | Load::Loading => {
                return skeleton(localization::text("extent_xray.summary.loading_label"));
            }
            Load::NotConnected => {
                return state_block(
                    IconName::Info,
                    Theme::text_dim(),
                    localization::text("extent_xray.summary.not_connected_title"),
                    localization::text("extent_xray.summary.not_connected_body"),
                    None,
                );
            }
            Load::Error(error) => return self.fetch_error(Request::Details, error, cx),
            Load::Ready(d) => d,
        };
        let not_reported = || localization::text("extent_xray.summary.not_reported_value");
        let count = |v: Option<u64>| v.map(group_digits).unwrap_or_else(not_reported);
        let bytes = |v: Option<u64>| v.map(short_bytes).unwrap_or_else(not_reported);
        let days = |v: Option<f64>| {
            v.map(|secs| {
                if model::is_unlimited_span(secs) {
                    return localization::text("extent_xray.summary.unlimited_value");
                }
                localization::format(
                    "extent_xray.summary.days_value",
                    &[("days", trim_number(secs / 86_400.0))],
                )
            })
            .unwrap_or_else(not_reported)
        };
        let ratio = details
            .compression_ratio()
            .map(format_ratio)
            .unwrap_or_else(not_reported);
        // Hot cache is compressed bytes: say so, with its share.
        let hot = match (details.hot_bytes, details.compressed_bytes) {
            (Some(hot), Some(compressed)) if compressed > 0 => localization::format(
                "extent_xray.summary.hot_cache_value",
                &[
                    ("size", short_bytes(hot)),
                    ("share", format_pct(hot as f64 * 100.0 / compressed as f64)),
                ],
            ),
            (hot, _) => bytes(hot),
        };
        let storage: Vec<(String, String)> = vec![
            (
                localization::text("extent_xray.summary.extents_label"),
                count(details.total_extents),
            ),
            (
                localization::text("extent_xray.summary.rows_label"),
                count(details.total_rows),
            ),
            (
                localization::text("extent_xray.summary.original_size_label"),
                bytes(details.original_bytes),
            ),
            (
                localization::text("extent_xray.summary.compressed_size_label"),
                bytes(details.compressed_bytes),
            ),
            (
                localization::text("extent_xray.summary.compression_ratio_label"),
                ratio,
            ),
            (
                localization::text("extent_xray.summary.hot_cache_label"),
                hot,
            ),
        ];
        // Policies are settings, not measurements: their own group.
        let policy: Vec<(String, String)> = vec![
            (
                localization::text("extent_xray.summary.retention_label"),
                days(details.retention_secs),
            ),
            (
                localization::text("extent_xray.summary.hot_span_label"),
                days(details.hot_span_secs),
            ),
        ];
        let group = |title: String, stats: Vec<(String, String)>| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(Theme::text_dim())
                        .child(title),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .gap_x(px(s(24.0)))
                        .gap_y(px(s(6.0)))
                        .children(stats.into_iter().map(|(label, value)| {
                            div()
                                .flex()
                                .flex_col()
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.85)))
                                        .text_color(Theme::text_dim())
                                        .child(label),
                                )
                                .child(div().font_family(Theme::editor_font_family()).child(value))
                        })),
                )
        };
        let mut block = div().flex().flex_col().gap(px(s(6.0))).child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(s(16.0)))
                .child(group(
                    localization::text("extent_xray.summary.storage_group"),
                    storage,
                ))
                .child(
                    div()
                        .pl(px(s(16.0)))
                        .border_l_1()
                        .border_color(Theme::border())
                        .child(group(
                            localization::text("extent_xray.summary.policy_group"),
                            policy,
                        )),
                ),
        );
        block = block.child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(with_mono_commands(
                    localization::format(
                        "extent_xray.summary.provenance_command_note",
                        &[("command", COMMAND_0)],
                    ),
                    &[DETAILS_COMMAND_NAME],
                )),
        );
        if details.is_empty_table() {
            block = block.child(state_block(
                IconName::Info,
                Theme::text_dim(),
                localization::text("extent_xray.summary.empty_table_title"),
                localization::text("extent_xray.summary.empty_table_body"),
                None,
            ));
        }
        block.into_any_element()
    }

    /// Charts, coverage, rules: everything built from the extent list.
    fn render_extent_sections(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let list = match &self.extents {
            // Denied details mean the extent list (same access) would be
            // denied too: say so instead of inviting a second request.
            Load::Idle if matches!(self.details, Load::Error(FetchError::Denied(_))) => {
                return state_block(
                    IconName::Info,
                    Theme::text_dim(),
                    localization::text("extent_xray.extents.idle_title"),
                    localization::text("extent_xray.extents.idle_after_denied_body"),
                    None,
                );
            }
            Load::Idle => {
                return state_block(
                    IconName::Info,
                    Theme::text_dim(),
                    localization::text("extent_xray.extents.idle_title"),
                    localization::format(
                        "extent_xray.extents.idle_body",
                        &[("count", group_digits(EXTENT_CAP as u64))],
                    ),
                    None,
                );
            }
            Load::Loading => {
                return skeleton(localization::text("extent_xray.extents.loading_label"));
            }
            Load::NotConnected => {
                return state_block(
                    IconName::Info,
                    Theme::text_dim(),
                    localization::text("extent_xray.extents.not_connected_title"),
                    localization::text("extent_xray.extents.not_connected_body"),
                    None,
                );
            }
            Load::Error(error) => return self.fetch_error(Request::Extents, error, cx),
            Load::Ready(list) => list,
        };
        if list.extents.is_empty() {
            return state_block(
                IconName::Info,
                Theme::text_dim(),
                localization::text("extent_xray.extents.empty_title"),
                localization::text("extent_xray.extents.empty_body"),
                None,
            );
        }
        let Some(derived) = self.derived.as_ref() else {
            return skeleton(localization::text("extent_xray.extents.loading_label"));
        };
        let (sizes, ages, findings) = (&derived.sizes, &derived.ages, &derived.findings);
        let mut col = div().flex().flex_col().gap(px(s(14.0)));
        if let Some(note) = coverage_note(derived.coverage) {
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .text_color(Theme::text_dim())
                    .child(
                        Icon::new(IconName::Info)
                            .size(px(Theme::inline_icon_size()))
                            .text_color(Theme::info()),
                    )
                    .child(note),
            );
        }
        // The health checks are the tool's answer: they come before the
        // charts that explain them, so they are on the first screen.
        col = col.child(self.render_rules(findings, list.extents.len(), cx));
        col = col.child(
            div()
                .relative()
                .flex()
                .flex_row()
                .gap(px(s(24.0)))
                .children(crate::debug_scroll::marker(
                    "xray-charts",
                    &self.upper_scroll,
                ))
                .child(self.render_size_chart(sizes, cx))
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .pl(px(s(24.0)))
                        .border_l_1()
                        .border_color(Theme::border())
                        .child(self.render_age_chart(ages, cx)),
                ),
        );
        if let Some(selection) = self.selection {
            let count = derived.selected_count;
            col = col.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(localization::format(
                        "extent_xray.chart.selection_note",
                        &[
                            ("bar_label", bar_label(selection)),
                            ("count", group_digits(count as u64)),
                        ],
                    ))
                    .child(
                        Button::new("extent-xray-clear-selection")
                            .xsmall()
                            .ghost()
                            .label(localization::text(
                                "extent_xray.chart.clear_selection_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.set_selection(None, cx))),
                    ),
            );
        }
        col.into_any_element()
    }

    fn render_size_chart(&self, d: &Distribution, cx: &mut Context<Self>) -> Div {
        let bars = (0..model::SIZE_BUCKETS)
            .map(|i| (BarSelection::Size(i), d.counts[i]))
            .collect();
        chart_card(
            localization::text("extent_xray.chart.size_title"),
            bars,
            d,
            self.selection,
            &self.bar_focus,
            "extent-xray-size",
            cx,
        )
    }

    fn render_age_chart(&self, d: &Distribution, cx: &mut Context<Self>) -> Div {
        let bars = AgeBand::ALL
            .iter()
            .map(|band| (BarSelection::Age(*band), d.counts[band.index()]))
            .collect();
        chart_card(
            localization::text("extent_xray.chart.age_title"),
            bars,
            d,
            self.selection,
            &self.bar_focus,
            "extent-xray-age",
            cx,
        )
    }

    fn render_rules(&self, findings: &[Finding], sampled: usize, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        // Thresholds last only as long as the tab; Reset is the way back
        // after experimenting. A small ghost button at the heading's right,
        // like the header actions (it was tiny text inside the caption).
        let thresholds_changed =
            self.thresholds != Thresholds::default() || !self.threshold_errors.is_empty();
        let mut list = div()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(section_title(localization::text("extent_xray.rules.title")))
                    .child(div().flex_1())
                    .when(thresholds_changed, |d| {
                        d.child(
                            Button::new("extent-xray-reset-thresholds")
                                .small()
                                .ghost()
                                .label(localization::text(
                                    "extent_xray.rules.reset_thresholds_button",
                                ))
                                .app_tooltip_text(localization::text(
                                    "extent_xray.rules.reset_thresholds_tooltip",
                                ))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_thresholds(window, cx)
                                })),
                        )
                    }),
            )
            .child(
                div()
                    .pb(px(s(4.0)))
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .text_color(Theme::text_dim())
                    .child(localization::format(
                        "extent_xray.rules.scope_note",
                        &[("count", group_digits(sampled as u64))],
                    )),
            );
        for finding in findings {
            list = list.child(self.render_finding(finding, cx));
        }
        list
    }

    fn render_finding(&self, finding: &Finding, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let (icon, color, word) = severity_glyph(finding.severity);
        let rule = finding.rule;
        let inputs: Vec<AnyElement> = self
            .threshold_inputs
            .iter()
            .filter(|(field, _)| field.rule() == rule)
            .map(|(field, input)| {
                let invalid = self.threshold_errors.contains(field);
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(4.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(threshold_label(*field)),
                    )
                    .child(div().w(px(s(64.0))).child(Input::new(input).xsmall()))
                    .when(invalid, |d| {
                        d.child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.85)))
                                .text_color(Theme::error())
                                .child(localization::format(
                                    "extent_xray.thresholds.invalid_value",
                                    &[("value", trim_number(self.thresholds.get(*field)))],
                                )),
                        )
                    })
                    .into_any_element()
            })
            .collect();
        let url = rule.doc_url();
        div()
            .flex()
            .flex_row()
            .items_start()
            .gap(px(s(8.0)))
            .py(px(s(6.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                div().pt(px(s(2.0))).child(
                    Icon::new(icon)
                        .size(px(Theme::inline_icon_size()))
                        .text_color(color),
                ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(s(2.0)))
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(s(8.0)))
                            .child(rule_name(rule))
                            .child(div().text_color(Theme::text_dim()).child(word)),
                    )
                    .child(div().child(evidence_text(&finding.evidence, &self.thresholds)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .text_color(Theme::text_dim())
                            .child(rule_cause(rule)),
                    )
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(s(12.0)))
                            .pt(px(s(2.0)))
                            .children(inputs),
                    ),
            )
            .child(
                Button::new(SharedString::from(format!(
                    "extent-xray-doc-{}",
                    rule.doc_id()
                )))
                .xsmall()
                .ghost()
                .icon(IconName::ExternalLink)
                .label(localization::text("extent_xray.rules.docs_button"))
                .on_click(cx.listener(move |_, _, _, cx| cx.open_url(url))),
            )
    }

    fn render_compare(&self) -> Option<Div> {
        let s = Theme::scaled;
        let id = self.compare_to.as_ref()?;
        let before = self.snapshots.iter().find(|snap| &snap.id == id)?;
        let now = &self.derived.as_ref()?.current;
        let deltas = model::compare(before, now);
        let cell = |text: String| {
            div()
                .w(px(s(130.0)))
                .flex_none()
                .text_right()
                .font_family(Theme::editor_font_family())
                .child(text)
        };
        let change_cell = |(text, muted): (String, bool)| {
            cell(text).when(muted, |d| {
                d.font(Theme::ui_font()).text_color(Theme::text_dim())
            })
        };
        let header = div()
            .flex()
            .flex_row()
            .text_color(Theme::text_dim())
            .child(
                div()
                    .w(px(s(200.0)))
                    .child(localization::text("extent_xray.compare.metric_column")),
            )
            .child(
                div()
                    .w(px(s(130.0)))
                    .text_right()
                    .child(localization::text("extent_xray.compare.snapshot_column")),
            )
            .child(
                div()
                    .w(px(s(130.0)))
                    .text_right()
                    .child(localization::text("extent_xray.compare.now_column")),
            )
            .child(
                div()
                    .w(px(s(130.0)))
                    .text_right()
                    .child(localization::text("extent_xray.compare.change_column")),
            );
        let caveat = model::sample_differs(before, now).then(|| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(6.0)))
                .pt(px(s(4.0)))
                .text_color(Theme::text_dim())
                .child(
                    Icon::new(IconName::TriangleAlert)
                        .size(px(Theme::inline_icon_size()))
                        .text_color(Theme::warning()),
                )
                .child(localization::text("extent_xray.compare.sample_caveat"))
        });
        let rows = deltas.iter().map(|d: &MetricDelta| {
            div()
                .flex()
                .flex_row()
                .h(px(Theme::row_height()))
                .items_center()
                .child(div().w(px(s(200.0))).child(metric_label(d.metric)))
                .child(cell(metric_value(d.metric, d.before)))
                .child(cell(metric_value(d.metric, d.after)))
                .child(change_cell(metric_change(d)))
        });
        Some(
            div()
                .flex()
                .flex_col()
                .child(section_title(localization::format(
                    "extent_xray.compare.title",
                    &[("saved_at", format_ms(before.saved_at_ms))],
                )))
                .child(header)
                .children(rows)
                .children(caveat),
        )
    }

    fn render_grid_area(&mut self, cx: &mut Context<Self>) -> AnyElement {
        match self.ensure_grid(cx) {
            Some(grid) => div().size_full().child(grid).into_any_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(Theme::text_dim())
                .child(localization::text("extent_xray.grid.placeholder"))
                .into_any_element(),
        }
    }
}

impl Render for ExtentXrayView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        self.ensure_inputs(window, cx);
        self.ensure_derived();
        let this = cx.entity();
        // The comparison is of summary figures, so it sits right under the
        // summary where picking a snapshot visibly changes something.
        let upper = div()
            .flex()
            .flex_col()
            .gap(px(s(14.0)))
            .p(px(s(14.0)))
            .child(self.render_scope_note())
            .child(self.render_summary(cx))
            .children(self.render_compare())
            .child(self.render_extent_sections(cx));
        let mut root = div()
            .id("extent-xray")
            .key_context("ExtentXray")
            .track_focus(&self.focus)
            // The app's Run key refreshes the details here; Shift+F5
            // reloads the extent list.
            .on_action(
                cx.listener(|this, _: &crate::app::ExecuteActiveQuery, _, cx| {
                    this.request(Request::Details, cx);
                }),
            )
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                let k = &event.keystroke;
                let m = &k.modifiers;
                match k.key.as_str() {
                    "f5" if m.shift && !m.control && !m.alt && !m.platform => {
                        this.request(Request::Extents, cx);
                        cx.stop_propagation();
                    }
                    "tab" if !m.control && !m.alt && !m.platform => {
                        if m.shift {
                            window.focus_prev(cx);
                        } else {
                            window.focus_next(cx);
                        }
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }))
            // Clicking anywhere in the tab gives it focus (unless a control
            // inside already took it), so the keys above work.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    if !this.focus.contains_focused(window, cx) {
                        window.focus(&this.focus, cx);
                    }
                }),
            )
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .size_full()
            .flex()
            .flex_col()
            .bg(Theme::bg())
            .font(Theme::ui_font())
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text())
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .id("extent-xray-upper")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(crate::debug_scroll::wants("xray-charts"), |d| {
                        d.track_scroll(&self.upper_scroll)
                    })
                    .child(upper),
            )
            .child(
                PaneDivider::horizontal("extent-xray-grid-divider", CollapseDirection::Down)
                    .label(localization::text("extent_xray.grid.divider_label"))
                    .collapsed(self.grid_collapsed)
                    .on_toggle({
                        let this = this.clone();
                        move |collapsed, _, app| {
                            this.update(app, |v, cx| {
                                v.grid_collapsed = collapsed;
                                cx.notify();
                            })
                        }
                    })
                    .on_drag_start({
                        let this = this.clone();
                        move |at, _, app| {
                            this.update(app, |v, _| v.drag = Some((at, v.grid_height)))
                        }
                    }),
            );
        if !self.grid_collapsed {
            root = root.child(
                div()
                    .h(px(self.grid_height))
                    .flex_none()
                    .child(self.render_grid_area(cx)),
            );
        }
        root
    }
}

// ---- render helpers -----------------------------------------------------------

fn section_title(text: String) -> Div {
    div()
        .pb(px(Theme::scaled(4.0)))
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
}

fn skeleton(label: String) -> AnyElement {
    let s = Theme::scaled;
    let bar = |width: f32| {
        div()
            .h(px(s(10.0)))
            .w(px(s(width)))
            .rounded(px(s(5.0)))
            .bg(Theme::text_dim().opacity(0.18))
    };
    div()
        .flex()
        .flex_col()
        .gap(px(s(10.0)))
        .children((0..4).map(|i| {
            div()
                .flex()
                .flex_row()
                .gap(px(s(12.0)))
                .child(bar(110.0))
                .child(bar(180.0 + (i as f32 % 3.0) * 60.0))
        }))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .into_any_element()
}

fn state_block(
    icon: IconName,
    color: Hsla,
    title: String,
    body: String,
    server: Option<AnyElement>,
) -> AnyElement {
    let s = Theme::scaled;
    let mut text = div()
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .min_w_0()
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
        .child(div().text_color(Theme::text_dim()).child(body));
    if let Some(server) = server {
        text = text.child(server);
    }
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(px(s(8.0)))
        .child(
            div().pt(px(s(2.0))).child(
                Icon::new(icon)
                    .size(px(Theme::inline_icon_size()))
                    .text_color(color),
            ),
        )
        .child(text)
        .into_any_element()
}

/// Placeholders for command names in a localized sentence: private-use
/// characters, so the translation stays whole and the commands (never
/// translated) are set in the editor's mono face by `with_mono_commands`.
const COMMAND_0: &str = "\u{E000}";
const COMMAND_1: &str = "\u{E001}";
/// Command names shown in notes; KQL, never translated.
const DETAILS_COMMAND_NAME: &str = ".show table details";
const EXTENTS_COMMAND_NAME: &str = ".show table extents";

/// `text` with each `COMMAND_n` placeholder replaced by `commands[n]` in
/// the editor font, the rest in the UI font.
fn with_mono_commands(text: String, commands: &[&str]) -> gpui::StyledText {
    let ui = Theme::ui_font();
    let mono = gpui::font(Theme::editor_font_family());
    let mut out = String::new();
    let mut runs: Vec<gpui::TextRun> = Vec::new();
    let mut push = |out: &mut String, piece: &str, font: &gpui::Font| {
        if piece.is_empty() {
            return;
        }
        out.push_str(piece);
        runs.push(gpui::TextRun {
            len: piece.len(),
            font: font.clone(),
            color: Theme::text_dim(),
            background_color: None,
            underline: None,
            strikethrough: None,
        });
    };
    let mut fixed = String::new();
    for ch in text.chars() {
        match (ch as u32)
            .checked_sub(0xE000)
            .and_then(|i| commands.get(i as usize))
        {
            Some(command) => {
                push(&mut out, &std::mem::take(&mut fixed), &ui);
                push(&mut out, command, &mono);
            }
            None => fixed.push(ch),
        }
    }
    push(&mut out, &fixed, &ui);
    gpui::StyledText::new(out).with_runs(runs)
}
