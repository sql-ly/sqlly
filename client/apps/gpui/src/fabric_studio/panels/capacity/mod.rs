//! Capacity state, prices, chargeback and cost estimates.
//!
//! Capacities come from Fabric, prices from the public Azure price list
//! (requested without a token) or from the user, and throttling and usage
//! from a KQL database that receives capacity events.

mod calculators;
mod load;
mod money;
mod overview;
mod power;

use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

use gpui::Task;
use gpui_component::IndexPath;
use sqlly_core::CellValue;
use sqlly_fabric::capacity::advisory::PriceChange;
use sqlly_fabric::capacity::chargeback::{self, GroupBy, ParsedUsage, Restated};
use sqlly_fabric::capacity::health::{self, ParsedWindows, StateChange};
use sqlly_fabric::capacity::overage::OverageConfig;
use sqlly_fabric::capacity::price::{CuPrice, PriceSource, format_amount};
use sqlly_fabric::capacity::retail::{PriceError, ReservationTerm, RetailPrices};
use sqlly_fabric::capacity::table::Table;
use sqlly_fabric::capacity::{kql, on_demand, sample, sku};
use sqlly_fabric::workspace_meta::Capacity;

use super::super::endpoint::EndpointAction;
use super::super::grid_cache::GridCache;
use super::super::*;
use super::{PanelQueryResult, alert_samples};
use crate::host_storage::{StorageArea, load_text, store_text};
use crate::tool_dialog::ToolQuerySet;

pub(super) const ICON: AppIcon = AppIcon::Statistics;

/// Hours of events the overview reads.
const EVENT_HOURS: u32 = 24;
/// Days of usage a chargeback covers.
const USAGE_DAYS: u32 = 30;
/// One Summary event arrives every 30 seconds.
const FEED_EVERY: Duration = Duration::from_secs(30);
/// Rows a grid shows before it scrolls.
const GRID_ROWS: usize = 14;
const PRICES_FILE: &str = "fabric_prices.json";
const SOURCE_FILE: &str = "fabric_capacity_source.json";
const USAGE_FILE: &str = "fabric_capacity_usage_days.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    Overview,
    Chargeback,
    Savings,
    Calculators,
    Changes,
}

/// A KQL read of the event tables.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Read {
    Windows,
    States,
    Usage,
}

#[derive(Default)]
struct Reading {
    /// The newest request; answers to older ones are dropped.
    request: u64,
    running: bool,
    error: Option<String>,
    /// The one capacity a usage query asked for.
    capacity: Option<String>,
}

/// Prices of one region. The last good read stays usable while a new one
/// runs or after it failed; its date is shown with every amount.
#[derive(Default)]
struct RegionPrice {
    prices: Option<RetailPrices>,
    loading: bool,
    /// Currency of the newest read; answers in another one are dropped.
    wanted: String,
    error: Option<PriceError>,
    changes: Vec<PriceChange>,
    /// True once a read was compared with an earlier one.
    compared: bool,
}

type GridEntity = Entity<sqlly_datatable::SqllyDataTable>;

/// Header and rows of a grid; also its signature.
type GridRows = (Vec<String>, Vec<Vec<String>>);

/// Text fields, created once.
struct Fields {
    currency: Entity<InputState>,
    own_price: Entity<InputState>,
    events_table: Entity<InputState>,
    usage_table: Entity<InputState>,
    paid: Entity<InputState>,
    reservation_hours: Entity<InputState>,
    on_demand_hours: Entity<InputState>,
    copilot_input: Entity<InputState>,
    copilot_cached: Entity<InputState>,
    copilot_output: Entity<InputState>,
    mirrored_gb: Entity<InputState>,
    copy_hours: Entity<InputState>,
    copy_throughput: Entity<InputState>,
    activity_runs: Entity<InputState>,
    cap_percent: Entity<InputState>,
    data_gb: Entity<InputState>,
    tables: Entity<InputState>,
    batches: Entity<InputState>,
    recommended: Entity<InputState>,
    pause_hours: Entity<InputState>,
    reserved_units: Entity<InputState>,
    confirm_name: Entity<InputState>,
}

pub(in crate::fabric_studio) struct PanelState {
    view: View,
    capacities: Load<Vec<Capacity>>,
    /// False when the capacity list stopped at its page limit.
    complete: bool,
    /// Id of the capacity every view is about.
    selected: Option<String>,
    prices: BTreeMap<String, RegionPrice>,
    /// Price lists kept from an earlier start, for the other sections.
    saved_prices: Vec<RetailPrices>,
    overage: HashMap<String, Load<OverageConfig>>,
    sources: Vec<(String, ResourceKey)>,
    /// (generation, inventory revision) `sources` was read from.
    sources_sig: Option<(u64, u64)>,
    source: Option<ResourceKey>,
    windows: Option<ParsedWindows>,
    /// False when the query held more windows than were kept.
    windows_complete: bool,
    states: BTreeMap<String, StateChange>,
    usage: Option<ParsedUsage>,
    /// False when a query or paste held more rows than were kept.
    usage_complete: bool,
    /// The one capacity `usage` was read for; `None` when it can hold any.
    usage_capacity: Option<String>,
    restated: Vec<Restated>,
    reads: HashMap<Read, Reading>,
    next_request: u64,
    feed: Option<Task<()>>,
    group: GroupBy,
    workload: usize,
    incremental: bool,
    grids: HashMap<&'static str, GridCache<GridRows, GridEntity>>,
    power: Option<power::PowerDialog>,
    power_frame: crate::dialog::DialogFrame,
    next_power: u64,
    fields: Fields,
    capacity_select: Entity<SelectState<Vec<String>>>,
    source_select: Entity<SelectState<SearchableVec<String>>>,
    workload_select: Entity<SelectState<Vec<String>>>,
    selects_dirty: bool,
    _subscriptions: Vec<Subscription>,
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let mut subscriptions = Vec::new();
        let mut field = |value: &'static str, cx: &mut Context<FabricStudioView>| {
            let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
            subscriptions.push(cx.subscribe(&input, |_this, _input, ev: &InputEvent, cx| {
                if let InputEvent::Change = ev {
                    cx.notify();
                }
            }));
            input
        };
        let fields = Fields {
            currency: field("USD", cx),
            own_price: field("", cx),
            events_table: field("", cx),
            usage_table: field("", cx),
            paid: field("", cx),
            reservation_hours: field("730", cx),
            on_demand_hours: field("", cx),
            copilot_input: field("", cx),
            copilot_cached: field("0", cx),
            copilot_output: field("", cx),
            mirrored_gb: field("", cx),
            copy_hours: field("", cx),
            copy_throughput: field("4", cx),
            activity_runs: field("0", cx),
            cap_percent: field("", cx),
            data_gb: field("", cx),
            tables: field("", cx),
            batches: field("", cx),
            recommended: field("", cx),
            pause_hours: field("12", cx),
            reserved_units: field("0", cx),
            confirm_name: field("", cx),
        };
        let capacity_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let source_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::<String>::new()), None, window, cx)
                .searchable(true)
        });
        let workloads: Vec<String> = on_demand::WORKLOADS
            .iter()
            .map(|w| w.name.to_string())
            .collect();
        let workload_select =
            cx.new(|cx| SelectState::new(workloads, Some(IndexPath::new(0)), window, cx));
        subscriptions.push(cx.subscribe_in(
            &capacity_select,
            window,
            |this: &mut FabricStudioView, _, ev: &SelectEvent<Vec<String>>, _w, cx| {
                if let SelectEvent::Confirm(Some(label)) = ev {
                    this.select_capacity(label.clone(), cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &source_select,
            window,
            |this: &mut FabricStudioView, _, ev: &SelectEvent<SearchableVec<String>>, _w, cx| {
                if let SelectEvent::Confirm(Some(label)) = ev {
                    let state = &mut this.panels.capacity;
                    state.source = state
                        .sources
                        .iter()
                        .find(|(l, _)| l == label)
                        .map(|(_, key)| key.clone());
                    cx.notify();
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &workload_select,
            window,
            |this: &mut FabricStudioView, _, ev: &SelectEvent<Vec<String>>, _w, cx| {
                if let SelectEvent::Confirm(Some(name)) = ev
                    && let Some(ix) = on_demand::WORKLOADS.iter().position(|w| w.name == name)
                {
                    this.panels.capacity.workload = ix;
                    cx.notify();
                }
            },
        ));
        Self {
            view: View::Overview,
            capacities: Load::NotLoaded,
            complete: true,
            selected: None,
            prices: BTreeMap::new(),
            saved_prices: load::saved_prices(),
            overage: HashMap::new(),
            sources: Vec::new(),
            sources_sig: None,
            source: None,
            windows: None,
            windows_complete: true,
            states: BTreeMap::new(),
            usage: None,
            usage_complete: true,
            usage_capacity: None,
            restated: Vec::new(),
            reads: HashMap::new(),
            next_request: 0,
            feed: None,
            group: GroupBy::Workspace,
            workload: 0,
            incremental: false,
            grids: HashMap::new(),
            power: None,
            power_frame: crate::dialog::DialogFrame::new_auto(Theme::scaled(560.0)),
            next_power: 0,
            fields,
            capacity_select,
            source_select,
            workload_select,
            selects_dirty: true,
            _subscriptions: subscriptions,
        }
    }

    /// Drops everything loaded for the previous account or sample. Prices
    /// are public and stay.
    pub(super) fn reset(&mut self) {
        self.capacities = Load::NotLoaded;
        self.complete = true;
        self.selected = None;
        self.overage.clear();
        self.sources.clear();
        self.sources_sig = None;
        self.source = None;
        self.windows = None;
        self.windows_complete = true;
        self.states.clear();
        self.usage = None;
        self.usage_complete = true;
        self.usage_capacity = None;
        self.restated.clear();
        self.reads.clear();
        self.feed = None;
        self.grids.clear();
        self.power = None;
        self.selects_dirty = true;
    }

    fn capacity(&self) -> Option<&Capacity> {
        let id = self.selected.as_ref()?;
        self.capacities.ready()?.iter().find(|c| c.id == *id)
    }

    fn reading(&self, read: Read) -> bool {
        self.reads.get(&read).is_some_and(|r| r.running)
    }

    fn read_error(&self, read: Read) -> Option<&str> {
        self.reads.get(&read)?.error.as_deref()
    }
}

/// The number typed in `input`. `None` when empty, negative or no number.
fn typed(input: &Entity<InputState>, cx: &App) -> Option<f64> {
    sqlly_fabric::capacity::table::number(input.read(cx).value().as_ref()).filter(|n| *n >= 0.0)
}

fn typed_text(input: &Entity<InputState>, cx: &App) -> Option<String> {
    let text = input.read(cx).value().trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn pct(value: f64) -> String {
    format!("{value:.1}%")
}

fn cu_hours(value: f64) -> String {
    format!("{value:.1}")
}

/// Unique also when two capacities share a name.
fn capacity_label(c: &Capacity, all: &[Capacity]) -> String {
    let twin = all
        .iter()
        .any(|o| o.id != c.id && o.display_name == c.display_name);
    if twin {
        format!("{} ({}, {})", c.display_name, c.sku, c.id)
    } else {
        format!("{} ({})", c.display_name, c.sku)
    }
}

fn is_paused(c: &Capacity) -> bool {
    !c.state.eq_ignore_ascii_case("Active")
}

fn price_error_text(e: &PriceError) -> String {
    match e {
        PriceError::NoPrices { region } => tf(
            "fabric_studio.capacity.price_none",
            &[("region", region.as_str())],
        ),
        PriceError::Unclear { region } => tf(
            "fabric_studio.capacity.price_unclear",
            &[("region", region.as_str())],
        ),
        PriceError::Throttled { .. } => t("fabric_studio.capacity.price_busy"),
        PriceError::BadInput(what) => tf(
            "fabric_studio.capacity.price_bad_input",
            &[("value", what.as_str())],
        ),
        PriceError::Failed(error) => tf(
            "fabric_studio.capacity.price_failed",
            &[("error", error.as_str())],
        ),
    }
}

/// A price another section borrows, and the lines that say where it is from.
pub(in crate::fabric_studio) struct SectionPrice {
    pub price: CuPrice,
    pub source: [String; 2],
}

/// A kept price only in the currency asked for: nothing is converted.
fn saved_price(saved: &[RetailPrices], region: &str, currency: &str) -> Option<CuPrice> {
    saved
        .iter()
        .find(|p| p.region == region && p.currency.eq_ignore_ascii_case(currency))?
        .cu_price()
        .ok()
}

impl FabricStudioView {
    pub(super) fn render_capacity(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.state.mode == Mode::Idle {
            return self.render_not_loaded(cx);
        }
        if self.state.mode == Mode::Sample && self.panels.capacity.capacities == Load::NotLoaded {
            self.load_sample_capacity();
        }
        self.sync_capacity_selects(window, cx);
        let view = self.panels.capacity.view;
        let body = match &self.panels.capacity.capacities {
            Load::NotLoaded => self.render_center_state(
                ICON,
                t("fabric_studio.capacity.not_loaded_title"),
                t("fabric_studio.capacity.not_loaded_body"),
                Some(
                    Button::new("fabric-capacity-first-load")
                        .primary()
                        .label(t("fabric_studio.capacity.load"))
                        .on_click(cx.listener(|this, _, _, cx| this.reload_capacity(cx))),
                ),
            ),
            Load::Loading => self.render_center_state(
                AppIcon::Loading,
                t("fabric_studio.capacity.loading_title"),
                t("fabric_studio.capacity.loading_body"),
                None,
            ),
            Load::Failed(f) => self.render_failure(f, RetryTarget::Panel(Section::Capacity), cx),
            Load::Ready(list) if list.is_empty() => self.render_center_state(
                ICON,
                t("fabric_studio.capacity.empty_title"),
                t("fabric_studio.capacity.empty_body"),
                None,
            ),
            Load::Ready(_) => match view {
                View::Overview => self.render_capacity_overview(cx),
                View::Chargeback => self.render_chargeback(cx),
                View::Savings => self.render_savings(cx),
                View::Calculators => self.render_calculators(cx),
                View::Changes => self.render_billing_changes(cx),
            },
        };
        let header = self.render_capacity_header(cx);
        let dialog = self.render_power_dialog(window, cx);
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("fabric-capacity-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .children(dialog)
            .into_any_element()
    }

    fn render_capacity_header(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let this = cx.entity();
        let loaded = state.capacities.ready().is_some_and(|c| !c.is_empty());
        let mut header = self.section_header(Section::Capacity, cx);
        if loaded {
            header = header
                .child(
                    div()
                        .w(s(260.0))
                        .child(Select::new(&state.capacity_select).small()),
                )
                .child(segmented_control(
                    "fabric-capacity-view",
                    [
                        (View::Overview, t("fabric_studio.capacity.view_overview")),
                        (
                            View::Chargeback,
                            t("fabric_studio.capacity.view_chargeback"),
                        ),
                        (View::Savings, t("fabric_studio.capacity.view_savings")),
                        (
                            View::Calculators,
                            t("fabric_studio.capacity.view_calculators"),
                        ),
                        (View::Changes, t("fabric_studio.capacity.view_changes")),
                    ],
                    state.view,
                    move |v, _w, app| {
                        this.update(app, |this, cx| {
                            this.panels.capacity.view = v;
                            cx.notify();
                        })
                    },
                ));
        }
        header
            .child(div().flex_1())
            .when(loaded && self.is_live(), |d| {
                d.child(
                    Button::new("fabric-capacity-reload")
                        .small()
                        .outline()
                        .label(t("fabric_studio.capacity.reload"))
                        .on_click(cx.listener(|this, _, _, cx| this.reload_capacity(cx))),
                )
            })
    }

    fn is_live(&self) -> bool {
        matches!(self.state.mode, Mode::Live { .. })
    }

    /// The price of a capacity's unit: the user's own, else Azure's for its
    /// region. `None` for a SKU without a price per unit or before a price
    /// was read.
    fn cu_price(&self, capacity: &Capacity, cx: &App) -> Option<CuPrice> {
        sku::f_sku_units(&capacity.sku)?;
        let state = &self.panels.capacity;
        let region = sku::arm_region(&capacity.region);
        if let Some(per_cu_hour) = typed(&state.fields.own_price, cx).filter(|p| *p > 0.0) {
            return Some(CuPrice {
                per_cu_hour,
                currency: self.currency(cx),
                region,
                source: PriceSource::Entered,
            });
        }
        if self.state.mode == Mode::Sample {
            return Some(sample::price());
        }
        state.prices.get(&region)?.prices.as_ref()?.cu_price().ok()
    }

    /// The capacities some section already loaded; empty when none did.
    pub(in crate::fabric_studio) fn loaded_capacities(&self) -> &[Capacity] {
        match self.panels.capacity.capacities.ready() {
            Some(all) if !all.is_empty() => all,
            _ => self.model_capacities(),
        }
    }

    /// The price for usage in a workspace, for the other sections: what the
    /// Capacity section shows for the workspace's capacity, or the list
    /// price it kept earlier. `None` when neither is known.
    pub(in crate::fabric_studio) fn workspace_price(
        &self,
        workspace_id: &str,
        cx: &App,
    ) -> Option<SectionPrice> {
        let workspace = self.state.inventory.ready()?.workspace(workspace_id)?;
        let state = &self.panels.capacity;
        let price = if self.state.mode == Mode::Sample {
            typed(&state.fields.own_price, cx)
                .filter(|p| *p > 0.0)
                .map_or_else(sample::price, |per_cu_hour| CuPrice {
                    per_cu_hour,
                    currency: self.currency(cx),
                    region: String::new(),
                    source: PriceSource::Entered,
                })
        } else {
            let id = workspace.capacity_id.as_deref()?;
            let capacity = self
                .loaded_capacities()
                .iter()
                .find(|c| c.id.eq_ignore_ascii_case(id))?;
            self.cu_price(capacity, cx).or_else(|| {
                sku::f_sku_units(&capacity.sku)?;
                let region = sku::arm_region(&capacity.region);
                saved_price(&state.saved_prices, &region, &self.currency(cx))
            })?
        };
        let source = [
            tf(
                "fabric_studio.capacity.price_from_section",
                &[("workspace", workspace.display_name.as_str())],
            ),
            self.price_basis(&price),
        ];
        Some(SectionPrice { price, source })
    }

    /// Azure's price list for the capacity's region, unless the user typed
    /// a price of their own.
    fn retail_for(&self, capacity: &Capacity, cx: &App) -> Option<&RetailPrices> {
        if typed(&self.panels.capacity.fields.own_price, cx).is_some_and(|p| p > 0.0) {
            return None;
        }
        self.region_prices(capacity)
    }

    fn region_prices(&self, capacity: &Capacity) -> Option<&RetailPrices> {
        if self.state.mode == Mode::Sample {
            return None;
        }
        self.panels
            .capacity
            .prices
            .get(&sku::arm_region(&capacity.region))?
            .prices
            .as_ref()
    }

    /// Reservation prices are always Azure's: a typed price is for
    /// pay-as-you-go hours.
    fn reservation_terms(&self, capacity: &Capacity) -> Vec<ReservationTerm> {
        if self.state.mode == Mode::Sample {
            return sample::reservation_terms();
        }
        self.region_prices(capacity)
            .map(RetailPrices::reservations)
            .unwrap_or_default()
    }

    /// Where a price came from, shown beside every amount.
    fn price_basis(&self, price: &CuPrice) -> String {
        let rate = format!("{} {}", price.per_cu_hour, price.currency);
        match price.source {
            PriceSource::RetailApi { fetched_at } => tf(
                "fabric_studio.capacity.basis_azure",
                &[
                    ("price", rate.as_str()),
                    ("region", price.region.as_str()),
                    ("date", utc(fetched_at).as_str()),
                ],
            ),
            PriceSource::Entered
                if self.state.mode == Mode::Sample && *price == sample::price() =>
            {
                tf(
                    "fabric_studio.capacity.basis_sample",
                    &[("price", rate.as_str())],
                )
            }
            PriceSource::Entered => tf(
                "fabric_studio.capacity.basis_own",
                &[("price", rate.as_str())],
            ),
        }
    }

    /// Fills the selects when their options changed and keeps them on the
    /// current choice.
    fn sync_capacity_selects(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sig = (self.generation, self.state.inv_rev);
        if self.panels.capacity.sources_sig != Some(sig) {
            let sources: Vec<(String, ResourceKey)> = self
                .state
                .inventory
                .ready()
                .map(|inv| {
                    inv.items
                        .iter()
                        .filter(|i| {
                            matches!(i.item_type, ItemType::KqlDatabase | ItemType::Eventhouse)
                        })
                        .map(|i| {
                            let workspace = inv
                                .workspace(&i.key.workspace_id)
                                .map(|w| w.display_name.as_str())
                                .unwrap_or_default();
                            let label = format!(
                                "{workspace} / {} ({})",
                                i.display_name,
                                item_type_label(&i.item_type)
                            );
                            (label, i.key.clone())
                        })
                        .collect()
                })
                .unwrap_or_default();
            let state = &mut self.panels.capacity;
            state.sources = sources;
            state.sources_sig = Some(sig);
            state.selects_dirty = true;
            if state.source.is_none() {
                self.restore_event_source(window, cx);
            }
        }
        if !std::mem::take(&mut self.panels.capacity.selects_dirty) {
            return;
        }
        let state = &self.panels.capacity;
        let all = state.capacities.ready().cloned().unwrap_or_default();
        let labels: Vec<String> = all.iter().map(|c| capacity_label(c, &all)).collect();
        let chosen = all
            .iter()
            .position(|c| Some(&c.id) == state.selected.as_ref());
        state.capacity_select.update(cx, |st, cx| {
            st.set_items(labels, window, cx);
            st.set_selected_index(chosen.map(IndexPath::new), window, cx);
        });
        let labels: Vec<String> = state.sources.iter().map(|(l, _)| l.clone()).collect();
        let chosen = state
            .sources
            .iter()
            .position(|(_, key)| Some(key) == state.source.as_ref());
        state.source_select.update(cx, |st, cx| {
            st.set_items(SearchableVec::new(labels), window, cx);
            st.set_selected_index(chosen.map(IndexPath::new), window, cx);
        });
    }

    // ---- shared blocks --------------------------------------------------------

    /// A grid that keeps its scroll position and sort until its rows change.
    fn capacity_grid(
        &mut self,
        slot: &'static str,
        headers: &[&'static str],
        rows: Vec<Vec<String>>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let shown = rows.len().min(GRID_ROWS) + 1;
        let signature: GridRows = (headers.iter().map(|h| t(h)).collect(), rows);
        let grid = self
            .panels
            .capacity
            .grids
            .entry(slot)
            .or_default()
            .get_or_build(signature.clone(), || {
                let (names, rows) = signature;
                let set = ToolQuerySet {
                    columns: names
                        .into_iter()
                        .map(|name| sqlly_core::ResultColumn {
                            name,
                            data_type: "nvarchar".to_string(),
                            nullable: false,
                        })
                        .collect(),
                    rows: rows
                        .into_iter()
                        .map(|r| r.into_iter().map(CellValue::String).collect())
                        .collect(),
                };
                crate::tool_dialog::build_result_grid(&set, cx)
            });
        let height = shown as f32 * Theme::row_height() * 1.35 + Theme::scaled(12.0);
        div()
            .mx(s(16.0))
            .h(px(height))
            .border_1()
            .border_color(Theme::border())
            .rounded(s(4.0))
            .overflow_hidden()
            .children(grid)
            .into_any_element()
    }

    fn capacity_field(label: &'static str, input: &Entity<InputState>, width: f32) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.88)))
                    .text_color(Theme::text_dim())
                    .child(t(label)),
            )
            .child(div().w(s(width)).child(Input::new(input).small()))
    }
}

/// A titled block of a view.
fn block(title: &'static str) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .gap(s(8.0))
        .py(s(12.0))
        .border_b_1()
        .border_color(Theme::border())
        .child(
            div()
                .px(s(16.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(Theme::text())
                .child(t(title)),
        )
}

fn line(text: String) -> Div {
    div()
        .px(s(16.0))
        .max_w(s(760.0))
        .whitespace_normal()
        .text_color(Theme::text())
        .child(text)
}

fn note(text: String) -> Div {
    line(text).text_color(Theme::text_dim())
}

fn warning(text: String) -> Div {
    div()
        .px(s(16.0))
        .flex()
        .flex_row()
        .items_start()
        .gap(s(6.0))
        .child(icon(AppIcon::Info, Theme::warning()))
        .child(
            div()
                .max_w(s(740.0))
                .min_w_0()
                .whitespace_normal()
                .text_color(Theme::text())
                .child(text),
        )
}

fn row() -> Div {
    div()
        .px(s(16.0))
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(s(12.0))
}

/// Opens the Microsoft page a figure comes from.
fn source_button(id: &'static str, url: &'static str) -> Button {
    Button::new(id)
        .xsmall()
        .ghost()
        .label(t("fabric_studio.capacity.source"))
        .tooltip(url)
        .on_click(move |_, _, _| {
            // The address is shown in the tooltip when no browser opens.
            let _ = crate::browser_open::open_in_browser(url);
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capacity(id: &str, name: &str) -> Capacity {
        Capacity {
            id: id.into(),
            display_name: name.into(),
            sku: "F64".into(),
            region: "West US 2".into(),
            state: "Active".into(),
        }
    }

    #[test]
    fn capacities_with_one_name_have_different_labels() {
        let all = [
            capacity("a", "Main"),
            capacity("b", "Main"),
            capacity("c", "Other"),
        ];
        assert_ne!(capacity_label(&all[0], &all), capacity_label(&all[1], &all));
        assert_eq!(capacity_label(&all[2], &all), "Other (F64)");
    }
}
