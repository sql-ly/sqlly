//! The Cost section: what the cluster costs, why, and what one change would
//! save. Inputs are filled from the cluster where it reports them and stay
//! editable; prices come from Azure's public list when asked for, or are
//! typed. The arithmetic is `sqlly_kusto::cost`.

mod fetch;
mod pages;

use std::collections::{BTreeMap, HashMap};

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::tab::{Tab, TabBar};
use gpui_component::{Disableable as _, IndexPath, Sizable as _};
use sqlly_core::kusto_endpoint::KustoEndpoint;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::cost::{
    self, AgeProfile, Billing, ClusterNodes, CpuBy, CpuShare, DatabaseSize, Decimal, Family,
    HotSpan, Ingestion, Inputs, Kept, ManualKey, PriceBook, PriceScope, PriceSource, SKUS, Sku,
    TableSize,
};

use super::StudioContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::extent_xray::model::FetchError;
use crate::localization;
use crate::theme::Theme;

const DEFAULT_ENGINE: &str = "Standard_E8ads_v5";
const DEFAULT_DATA_MANAGEMENT: &str = "Standard_E2ads_v5";
/// The size behind the dev/test tier.
const DEV_SKU: &str = "Standard_D11_v2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Page {
    Estimate,
    HotCache,
    Sizes,
    Savings,
    Usage,
    Fabric,
    Free,
    Logs,
    Exports,
}

impl Page {
    const ALL: [Self; 9] = [
        Self::Estimate,
        Self::HotCache,
        Self::Sizes,
        Self::Savings,
        Self::Usage,
        Self::Fabric,
        Self::Free,
        Self::Logs,
        Self::Exports,
    ];

    fn label(self) -> String {
        localization::text(match self {
            Self::Estimate => "kusto_studio.cost.tabs.estimate",
            Self::HotCache => "kusto_studio.cost.tabs.hot_cache",
            Self::Sizes => "kusto_studio.cost.tabs.sizes",
            Self::Savings => "kusto_studio.cost.tabs.savings",
            Self::Usage => "kusto_studio.cost.tabs.usage",
            Self::Fabric => "kusto_studio.cost.tabs.fabric",
            Self::Free => "kusto_studio.cost.tabs.free",
            Self::Logs => "kusto_studio.cost.tabs.logs",
            Self::Exports => "kusto_studio.cost.tabs.exports",
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Field {
    Region,
    Currency,
    EngineNodes,
    DataManagementNodes,
    Hours,
    GbPerDay,
    Compression,
    HotDays,
    RetentionDays,
    Operations,
    EgressGb,
    WhatIfDays,
    MinCores,
    ResourceGroup,
    HoursPerDay,
    DaysPerWeek,
    MinNodes,
    MaxNodes,
    AverageNodes,
    LogGbPerDay,
    ExportTable,
    ExportTag,
    Price(ManualKey),
}

/// Fields and what they start with. Prices start blank.
const FIELDS: [(Field, &str); 22] = [
    (Field::Region, ""),
    (Field::Currency, "USD"),
    (Field::EngineNodes, "2"),
    (Field::DataManagementNodes, "2"),
    (Field::Hours, "730"),
    (Field::GbPerDay, "100"),
    (Field::Compression, "10"),
    (Field::HotDays, "31"),
    (Field::RetentionDays, "365"),
    (Field::Operations, "0"),
    (Field::EgressGb, "0"),
    (Field::WhatIfDays, "7"),
    (Field::MinCores, "16"),
    (Field::ResourceGroup, ""),
    (Field::HoursPerDay, "10"),
    (Field::DaysPerWeek, "5"),
    (Field::MinNodes, "2"),
    (Field::MaxNodes, "4"),
    (Field::AverageNodes, "3"),
    (Field::LogGbPerDay, "100"),
    (Field::ExportTable, "Costs"),
    (Field::ExportTag, "Environment"),
];

/// Rows read, and whether the answer was cut short.
type Rows<T> = (Vec<T>, bool);
type Choice = Entity<SelectState<Vec<String>>>;

/// The engine size the cluster reported, until it is shown. A size picked by
/// hand is never replaced, whichever comes first.
#[derive(Default)]
struct ReportedEngine {
    picked: bool,
    waiting: Option<&'static str>,
}

impl ReportedEngine {
    fn pick(&mut self) {
        self.picked = true;
    }

    fn report(&mut self, name: Option<&'static str>) {
        self.waiting = name;
    }

    /// The size to show now, once.
    fn take(&mut self) -> Option<&'static str> {
        self.waiting.take().filter(|_| !self.picked)
    }
}

pub struct CostView {
    ctx: StudioContext,
    page: Page,
    fields: HashMap<Field, Entity<InputState>>,
    /// What SQLLY last put in a field, and whether the cluster reported it.
    /// A field that differs was edited, and is never overwritten.
    filled: HashMap<Field, (String, bool)>,
    /// Values to put in fields at the next paint, which has the window.
    pending: Vec<(Field, String)>,
    reported_engine: ReportedEngine,
    /// The table list is newer than the entries of `scope`.
    tables_arrived: bool,
    engine: Choice,
    data_management: Choice,
    vm_billing: Choice,
    markup_billing: Choice,
    /// The first entry is the whole database.
    scope: Choice,
    zone_redundant: bool,
    dev_test: bool,
    autostop: bool,
    cpu_by: CpuBy,
    prices: Load<PriceBook>,
    /// Counts price requests, so a late answer to an old one is dropped.
    price_request: u64,
    nodes: Load<Option<ClusterNodes>>,
    databases: Load<Rows<DatabaseSize>>,
    tables: Load<Rows<TableSize>>,
    ingestion: Load<Option<Ingestion>>,
    ages: Load<AgeProfile>,
    cpu: Load<Option<Rows<CpuShare>>>,
    schema: Load<Option<(u64, u64)>>,
    views: Load<Option<i64>>,
    running: HashMap<&'static str, CancelOnDrop>,
    /// Grids by id, rebuilt only when their rows change.
    grids: HashMap<&'static str, (RawTable, Entity<SqllyDataTable>)>,
}

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| CostView::new(ctx, window, cx)).into()
}

fn choice(
    items: Vec<String>,
    selected: usize,
    window: &mut Window,
    cx: &mut Context<CostView>,
) -> Choice {
    let select = cx.new(|cx| SelectState::new(items, Some(IndexPath::new(selected)), window, cx));
    watch(&select, cx);
    select
}

fn watch(select: &Choice, cx: &mut Context<CostView>) {
    cx.subscribe(select, |_, _, _: &SelectEvent<Vec<String>>, cx| cx.notify())
        .detach();
}

fn billing_choice(window: &mut Window, cx: &mut Context<CostView>) -> Choice {
    let select = cx.new(|cx| {
        let labels = localization::select_labels(window, cx, || {
            vec![
                localization::text("kusto_studio.cost.billing.pay_as_you_go"),
                localization::text("kusto_studio.cost.billing.one_year"),
                localization::text("kusto_studio.cost.billing.three_years"),
            ]
        });
        SelectState::new(labels, Some(IndexPath::new(0)), window, cx)
    });
    watch(&select, cx);
    select
}

/// A figure as the text of an input: at most two places, no grouping.
fn input_text(value: Decimal) -> String {
    format!("{}", (value.to_display() * 100.0).round() / 100.0)
}

/// What a table's policies put in the boxes for days kept and days hot. Empty
/// text is no limit; `None` leaves the example, as the policy was not read.
fn day_boxes(kept: Option<Kept>, hot: Option<HotSpan>) -> (Option<String>, Option<String>) {
    let kept = kept.map(|kept| match kept {
        Kept::Forever => String::new(),
        Kept::Days(days) => input_text(days),
    });
    let hot = hot.map(|hot| match hot {
        // Data is hot for as long as it is there.
        HotSpan::Everything => kept.clone().unwrap_or_default(),
        HotSpan::Days(days) => input_text(days),
    });
    (kept, hot)
}

impl CostView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let names: Vec<String> = SKUS.iter().map(|s| s.name.to_string()).collect();
        let position = |name: &str| SKUS.iter().position(|s| s.name == name).unwrap_or(0);
        let engine = choice(names.clone(), position(DEFAULT_ENGINE), window, cx);
        let data_management = choice(names, position(DEFAULT_DATA_MANAGEMENT), window, cx);
        let vm_billing = billing_choice(window, cx);
        let markup_billing = billing_choice(window, cx);
        let scope = choice(
            vec![localization::text("kusto_studio.cost.hot.whole_database")],
            0,
            window,
            cx,
        );
        // Sent only for a choice made in the list, not when SQLLY sets it.
        cx.subscribe(&engine, |this, _, _: &SelectEvent<Vec<String>>, _| {
            this.reported_engine.pick();
        })
        .detach();
        cx.subscribe(&scope, |this, _, _: &SelectEvent<Vec<String>>, _| {
            // The profile belongs to what was selected before.
            this.ages = Load::Idle;
            this.running.remove("ages");
        })
        .detach();
        let mut view = Self {
            page: Page::Estimate,
            fields: HashMap::new(),
            filled: HashMap::new(),
            pending: Vec::new(),
            reported_engine: ReportedEngine::default(),
            tables_arrived: false,
            engine,
            data_management,
            vm_billing,
            markup_billing,
            scope,
            zone_redundant: false,
            dev_test: false,
            autostop: true,
            cpu_by: CpuBy::default(),
            prices: Load::Idle,
            price_request: 0,
            nodes: Load::Idle,
            databases: Load::Idle,
            tables: Load::Idle,
            ingestion: Load::Idle,
            ages: Load::Idle,
            cpu: Load::Idle,
            schema: Load::Idle,
            views: Load::Idle,
            running: HashMap::new(),
            grids: HashMap::new(),
            ctx,
        };
        let region = view
            .host()
            .and_then(|host| cost::region_of_host(&host))
            .unwrap_or_default();
        let from_host = !region.is_empty();
        let prices = ManualKey::ALL.map(|key| (Field::Price(key), ""));
        for (field, start) in FIELDS.into_iter().chain(prices) {
            let start = if field == Field::Region {
                region.clone()
            } else {
                start.to_string()
            };
            let empty = match field {
                Field::HotDays => Some("kusto_studio.cost.estimate.hot_days_placeholder"),
                Field::RetentionDays => Some("kusto_studio.cost.estimate.retention_placeholder"),
                _ => None,
            };
            let input = cx.new(|cx| {
                let input = InputState::new(window, cx);
                match empty {
                    Some(key) => {
                        input.placeholder(localization::input_placeholder(window, cx, key))
                    }
                    None => input,
                }
            });
            input.update(cx, |state, cx| state.set_value(start.clone(), window, cx));
            cx.subscribe(&input, |_, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            })
            .detach();
            view.fields.insert(field, input);
            view.filled
                .insert(field, (start, field == Field::Region && from_host));
        }
        // The list's first entry is app text; the tables keep their places.
        cx.observe_global_in::<localization::LocalizationChanged>(window, |this, window, cx| {
            let at = Self::row(&this.scope, cx);
            this.set_scope_items(at, window, cx);
        })
        .detach();
        view.read_cluster(cx);
        view
    }

    fn set_scope_items(&mut self, selected: usize, window: &mut Window, cx: &mut Context<Self>) {
        let mut items = vec![localization::text("kusto_studio.cost.hot.whole_database")];
        if let Some((tables, _)) = self.tables.ready() {
            items.extend(tables.iter().map(|t| t.name.clone()));
        }
        self.scope.update(cx, |select, cx| {
            select.set_items(items, window, cx);
            select.set_selected_index(Some(IndexPath::new(selected)), window, cx);
        });
    }

    fn host(&self) -> Option<String> {
        KustoEndpoint::parse(&self.ctx.profile.server)
            .ok()
            .map(|endpoint| endpoint.host)
    }

    // ---- fields ------------------------------------------------------------

    fn text(&self, field: Field, cx: &App) -> String {
        self.fields
            .get(&field)
            .map(|input| input.read(cx).value().trim().to_string())
            .unwrap_or_default()
    }

    /// The number typed in `field`, in the user's own decimal mark. `None`
    /// for anything that is not a number of zero or more.
    fn number(&self, field: Field, cx: &App) -> Option<Decimal> {
        let value = localization::parse_decimal(&self.text(field, cx))?;
        Decimal::parse(&format!("{value}"))
    }

    /// An empty box of days means no limit.
    fn is_unlimited(&self, field: Field, cx: &App) -> bool {
        matches!(field, Field::HotDays | Field::RetentionDays) && self.text(field, cx).is_empty()
    }

    fn whole(&self, field: Field, cx: &App) -> Option<u64> {
        let value = self.number(field, cx)?;
        (Decimal::whole(value.ceil()) == value).then(|| value.ceil())
    }

    /// Fill `field` from the cluster at the next paint, unless it was edited.
    fn fill(&mut self, field: Field, value: String) {
        self.pending.push((field, value));
    }

    fn apply_pending(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (field, value) in std::mem::take(&mut self.pending) {
            let edited = self
                .filled
                .get(&field)
                .is_some_and(|(before, _)| *before != self.text(field, cx));
            if edited {
                continue;
            }
            if let Some(input) = self.fields.get(&field) {
                input.update(cx, |state, cx| state.set_value(value.clone(), window, cx));
            }
            self.filled.insert(field, (value, true));
        }
        if let Some(name) = self.reported_engine.take()
            && let Some(at) = SKUS.iter().position(|s| s.name == name)
        {
            self.engine.update(cx, |select, cx| {
                select.set_selected_index(Some(IndexPath::new(at)), window, cx);
            });
        }
        if std::mem::take(&mut self.tables_arrived) {
            self.set_scope_items(0, window, cx);
        }
    }

    /// The value still is what the cluster reported.
    fn is_reported(&self, field: Field, cx: &App) -> bool {
        self.filled
            .get(&field)
            .is_some_and(|(value, reported)| *reported && *value == self.text(field, cx))
    }

    fn row(select: &Choice, cx: &App) -> usize {
        select
            .read(cx)
            .selected_index(cx)
            .map_or(0, |index| index.row)
    }

    fn chosen_sku(select: &Choice, cx: &App) -> &'static Sku {
        &SKUS[Self::row(select, cx).min(SKUS.len() - 1)]
    }

    fn billing(select: &Choice, cx: &App) -> Billing {
        Billing::ALL[Self::row(select, cx).min(Billing::ALL.len() - 1)]
    }

    /// The table the hot-cache page looks at; `None` for the database.
    fn scope_table(&self, cx: &App) -> Option<String> {
        if Self::row(&self.scope, cx) == 0 {
            return None;
        }
        self.scope.read(cx).selected_value().cloned()
    }

    fn inputs(&self, cx: &App) -> Option<Inputs> {
        let dev = self.dev_test;
        let nodes = |field| {
            if dev { Some(1) } else { self.whole(field, cx) }
        };
        let engine = if dev {
            cost::sku(DEV_SKU)?
        } else {
            Self::chosen_sku(&self.engine, cx)
        };
        // The outer `None` is a box that is not a number.
        let days = |field| {
            if self.is_unlimited(field, cx) {
                Some(None)
            } else {
                self.number(field, cx).map(Some)
            }
        };
        Some(Inputs {
            engine,
            engine_nodes: nodes(Field::EngineNodes)?,
            data_management: Self::chosen_sku(&self.data_management, cx),
            data_management_nodes: nodes(Field::DataManagementNodes)?,
            hours: self.number(Field::Hours, cx)?,
            vm_billing: Self::billing(&self.vm_billing, cx),
            markup_billing: Self::billing(&self.markup_billing, cx),
            gb_per_day: self.number(Field::GbPerDay, cx)?,
            compression: self.number(Field::Compression, cx)?,
            hot_days: days(Field::HotDays)?,
            retention_days: days(Field::RetentionDays)?,
            zone_redundant: self.zone_redundant,
            operations: self.number(Field::Operations, cx)?,
            egress_gb: self.number(Field::EgressGb, cx)?,
            dev_test: dev,
        })
    }

    fn price_source(&self, cx: &App) -> PriceSource {
        let typed: BTreeMap<ManualKey, Decimal> = ManualKey::ALL
            .into_iter()
            .filter_map(|key| Some((key, self.number(Field::Price(key), cx)?)))
            .collect();
        PriceSource {
            book: self.current_book(cx).cloned(),
            typed,
        }
    }

    /// The price list, only while it is for the region and currency asked
    /// for now: prices of another region are not this one's.
    fn current_book(&self, cx: &App) -> Option<&PriceBook> {
        let scope = self.price_scope(cx)?;
        self.prices.ready().filter(|book| book.scope == scope)
    }

    fn price_scope(&self, cx: &App) -> Option<PriceScope> {
        PriceScope::new(
            &self.text(Field::Region, cx),
            &self.text(Field::Currency, cx),
        )
    }

    /// The hot gigabytes of the whole cluster, as it reports them.
    fn cluster_hot_gb(&self) -> Option<Decimal> {
        self.sum_databases(|db| db.hot)
    }

    fn cluster_stored_gb(&self) -> Option<Decimal> {
        self.sum_databases(|db| db.stored)
    }

    /// `None` when any database is missing from the answer or has no figure.
    fn sum_databases(&self, size: impl Fn(&DatabaseSize) -> Option<u64>) -> Option<Decimal> {
        let (databases, truncated) = self.databases.ready()?;
        if *truncated || databases.is_empty() {
            return None;
        }
        databases
            .iter()
            .try_fold(0_u64, |sum, db| sum.checked_add(size(db)?))
            .map(cost::bytes_to_gb)
    }

    // ---- reads -------------------------------------------------------------

    fn read<T: 'static>(
        &mut self,
        id: &'static str,
        command: String,
        slot: fn(&mut Self) -> &mut Load<T>,
        cx: &mut Context<Self>,
        parse: impl FnOnce(&mut Self, RawTable) -> T + 'static,
    ) {
        *slot(self) = Load::Loading;
        let ctx = self.ctx.clone();
        let guard = kit::run_read(&ctx, command, cx, move |this: &mut Self, result, _| {
            this.running.remove(id);
            let load = match result {
                Ok(table) => Load::Ready(parse(this, table)),
                Err(error) => Load::Error(error),
            };
            *slot(this) = load;
        });
        self.running.insert(id, guard);
        cx.notify();
    }

    fn read_cluster(&mut self, cx: &mut Context<Self>) {
        self.read(
            "nodes",
            ".show cluster".to_string(),
            |v| &mut v.nodes,
            cx,
            |this, table| {
                let nodes = cost::cluster_nodes(&table);
                if let Some(nodes) = nodes {
                    this.fill(Field::EngineNodes, nodes.nodes.to_string());
                    if let Some(cores) = nodes.cores {
                        this.fill(Field::MinCores, (nodes.nodes * cores).to_string());
                        this.reported_engine.report(
                            SKUS.iter()
                                .filter(|s| s.cores == cores)
                                .find(|s| s.family == Family::Compute)
                                .map(|s| s.name),
                        );
                    }
                }
                nodes
            },
        );
        self.read(
            "databases",
            ".show cluster databases datastats".to_string(),
            |v| &mut v.databases,
            cx,
            |this, table| {
                let sizes = cost::database_sizes(&table);
                let sum = |size: fn(&DatabaseSize) -> Option<u64>| {
                    sizes
                        .iter()
                        .try_fold(0_u64, |sum, db| sum.checked_add(size(db)?))
                        .map(cost::bytes_to_gb)
                };
                if let (Some(original), Some(stored)) = (sum(|d| d.original), sum(|d| d.stored))
                    && let Some(ratio) = original.over(stored).filter(|r| !r.is_zero())
                {
                    this.fill(Field::Compression, input_text(ratio));
                }
                (sizes, table.truncated)
            },
        );
        self.read(
            "tables",
            ".show tables details".to_string(),
            |v| &mut v.tables,
            cx,
            |this, table| {
                let tables = cost::table_sizes(&table);
                this.tables_arrived = true;
                // The largest table's policies stand for the cluster until
                // the user says otherwise; the page names the table.
                if let Some(largest) = tables.iter().max_by_key(|t| t.stored) {
                    let (kept, hot) = day_boxes(
                        cost::retention(largest.retention_policy.as_deref()),
                        cost::hot_span(largest.caching_policy.as_deref()),
                    );
                    if let Some(days) = kept {
                        this.fill(Field::RetentionDays, days);
                    }
                    if let Some(days) = hot {
                        this.fill(Field::HotDays, days);
                    }
                }
                (tables, table.truncated)
            },
        );
    }

    fn measure_ingestion(&mut self, cx: &mut Context<Self>) {
        self.read(
            "ingestion",
            cost::ingestion_command(),
            |v| &mut v.ingestion,
            cx,
            |this, table| {
                let read = cost::ingestion(&table);
                if let Some(read) = read {
                    this.fill(Field::GbPerDay, input_text(read.gb_per_day));
                    if let Some(ratio) = read.compression {
                        this.fill(Field::Compression, input_text(ratio));
                    }
                }
                read
            },
        );
    }

    fn measure_ages(&mut self, cx: &mut Context<Self>) {
        let table = self.scope_table(cx);
        let command = cost::age_profile_command(&self.ctx.database(), table.as_deref());
        self.read(
            "ages",
            command,
            |v| &mut v.ages,
            cx,
            |_, table| AgeProfile::read(&table),
        );
    }

    fn read_cpu(&mut self, by: CpuBy, cx: &mut Context<Self>) {
        self.cpu_by = by;
        self.read(
            "cpu",
            cost::cpu_shares_command(by, 7),
            |v| &mut v.cpu,
            cx,
            |_, table| cost::cpu_shares(&table).map(|shares| (shares, table.truncated)),
        );
    }

    fn read_free_usage(&mut self, cx: &mut Context<Self>) {
        self.read(
            "schema",
            cost::schema_counts_command(&self.ctx.database()),
            |v| &mut v.schema,
            cx,
            |_, table| cost::schema_counts(&table),
        );
        self.read(
            "views",
            ".show materialized-views | summarize Views = count()".to_string(),
            |v| &mut v.views,
            cx,
            |_, table| table.integer(0, &["Views"]),
        );
    }

    fn fetch_prices(&mut self, cx: &mut Context<Self>) {
        let Some(scope) = self.price_scope(cx) else {
            return;
        };
        self.price_request += 1;
        let request = self.price_request;
        self.prices = Load::Loading;
        let task = crate::tokio_handle().spawn(fetch::prices(scope));
        cx.spawn(async move |this, cx| {
            let answer = match task.await {
                Ok(answer) => answer,
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |this, cx| {
                if this.price_request != request {
                    return;
                }
                this.prices = match answer {
                    Ok(book) => Load::Ready(book),
                    Err(error) => Load::Error(FetchError::Failed(error)),
                };
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn open_page(&mut self, page: Page, cx: &mut Context<Self>) {
        self.page = page;
        match page {
            Page::Usage if matches!(self.cpu, Load::Idle) => self.read_cpu(self.cpu_by, cx),
            Page::Free if matches!(self.schema, Load::Idle) => self.read_free_usage(cx),
            _ => {}
        }
        cx.notify();
    }

    // ---- pieces ------------------------------------------------------------

    fn currency(&self, cx: &App) -> String {
        self.text(Field::Currency, cx).to_ascii_uppercase()
    }

    /// An amount with its currency, or "unknown". Never zero for unknown.
    fn money(&self, amount: Option<Decimal>, cx: &App) -> String {
        match amount {
            Some(amount) => format!(
                "{} {}",
                localization::decimal(amount.to_display(), 2),
                self.currency(cx)
            ),
            None => localization::text("kusto_studio.cost.shared.unknown"),
        }
    }

    /// A labelled input. `note` says where a value came from.
    fn input(&self, label: String, field: Field, cx: &App) -> AnyElement {
        let s = Theme::scaled;
        let text = matches!(
            field,
            Field::Region
                | Field::Currency
                | Field::ResourceGroup
                | Field::ExportTable
                | Field::ExportTag
        );
        let whole = matches!(
            field,
            Field::EngineNodes
                | Field::DataManagementNodes
                | Field::MinCores
                | Field::MinNodes
                | Field::MaxNodes
                | Field::WhatIfDays
        );
        let wrong = !(text || self.is_unlimited(field, cx))
            && if whole {
                self.whole(field, cx).is_none()
            } else {
                self.number(field, cx).is_none()
            };
        div()
            .w(px(s(210.0)))
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .child(div().text_color(Theme::text_dim()).child(label))
            .children(
                self.fields
                    .get(&field)
                    .map(|input| Input::new(input).small()),
            )
            .when(wrong, |d| {
                d.child(note(
                    localization::text("kusto_studio.cost.shared.not_a_number"),
                    Theme::error(),
                ))
            })
            .when(self.is_reported(field, cx), |d| {
                d.child(note(
                    localization::text("kusto_studio.cost.shared.from_cluster"),
                    Theme::text_dim(),
                ))
            })
            .into_any_element()
    }

    fn select(label: String, select: &Choice, disabled: bool) -> AnyElement {
        let s = Theme::scaled;
        div()
            .w(px(s(210.0)))
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .child(div().text_color(Theme::text_dim()).child(label))
            .child(Select::new(select).small().disabled(disabled))
            .into_any_element()
    }

    /// A grid over `table`, kept until its rows change.
    fn grid(&mut self, id: &'static str, table: RawTable, cx: &mut Context<Self>) -> AnyElement {
        let stale = self.grids.get(id).is_none_or(|(rows, _)| *rows != table);
        if stale {
            match kit::grid(&table, cx) {
                Some(grid) => self.grids.insert(id, (table, grid)),
                None => self.grids.remove(id),
            };
        }
        let grid = self.grids.get(id).map(|(_, grid)| grid.clone());
        div()
            .h(px(Theme::scaled(300.0)))
            .children(grid)
            .into_any_element()
    }

    /// Region, currency, the price request, and how old the prices are.
    fn price_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let ready = self.price_scope(cx).is_some();
        let loading = self.prices.is_loading();
        let state = match &self.prices {
            Load::Loading => note(
                localization::text("kusto_studio.cost.prices.reading"),
                Theme::text_dim(),
            )
            .into_any_element(),
            Load::Error(error) => kit::error_block(error),
            _ => match self.current_book(cx) {
                Some(book) => {
                    let time = book.fetched_at.format("%Y-%m-%d %H:%M UTC").to_string();
                    div()
                        .flex()
                        .flex_col()
                        .child(note(
                            localization::format(
                                "kusto_studio.cost.prices.read_at",
                                &[
                                    ("region", book.scope.region()),
                                    ("currency", book.scope.currency()),
                                    ("time", time.as_str()),
                                ],
                            ),
                            Theme::text_dim(),
                        ))
                        .when(book.partial, |d| {
                            d.child(note(
                                localization::text("kusto_studio.cost.prices.partial"),
                                Theme::warning(),
                            ))
                        })
                        .into_any_element()
                }
                None => note(
                    localization::text("kusto_studio.cost.prices.none"),
                    Theme::warning(),
                )
                .into_any_element(),
            },
        };
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_start()
                    .gap(px(s(10.0)))
                    .child(self.input(
                        localization::text("kusto_studio.cost.prices.region_label"),
                        Field::Region,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.prices.currency_label"),
                        Field::Currency,
                        cx,
                    ))
                    .child(kit::beside_boxes(
                        Button::new("kusto-cost-fetch")
                            .small()
                            .primary()
                            .disabled(!ready || loading)
                            .label(localization::text("kusto_studio.cost.prices.get_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.fetch_prices(cx))),
                    )),
            )
            .child(note(
                localization::text("kusto_studio.cost.prices.privacy"),
                Theme::text_dim(),
            ))
            .child(state)
            .into_any_element()
    }
}

/// A small line of text under something.
fn note(text: String, color: gpui::Hsla) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(color)
        .child(text)
}

fn heading(text: String) -> gpui::Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

fn form() -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_start()
        .gap(px(s(12.0)))
}

impl Render for CostView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.apply_pending(window, cx);
        let selected = Page::ALL.iter().position(|p| *p == self.page).unwrap_or(0);
        let mut tabs = TabBar::new("kusto-cost-tabs")
            .segmented()
            .small()
            .selected_index(selected)
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                if let Some(page) = Page::ALL.get(*index) {
                    this.open_page(*page, cx);
                }
            }));
        for page in Page::ALL {
            tabs = tabs.child(Tab::new().label(page.label()));
        }
        let priced = !matches!(self.page, Page::Free | Page::Exports);
        let body = self.body(cx);
        kit::page(
            "kusto-cost",
            localization::text("kusto_studio.cost.shared.title"),
            localization::text("kusto_studio.cost.shared.summary"),
        )
        .child(tabs)
        .when(priced, |d| d.child(self.price_bar(cx)))
        .child(body)
    }
}

#[cfg(test)]
mod tests {
    use super::{Decimal, HotSpan, Kept, ReportedEngine, day_boxes};

    #[test]
    fn a_table_without_a_limit_does_not_keep_the_example_days() {
        let text = |text: &str| Some(text.to_string());
        let days = Decimal::whole;
        for (kept, hot, boxes) in [
            (
                Some(Kept::Forever),
                Some(HotSpan::Everything),
                (text(""), text("")),
            ),
            (
                Some(Kept::Forever),
                Some(HotSpan::Days(days(7))),
                (text(""), text("7")),
            ),
            (
                Some(Kept::Days(days(90))),
                Some(HotSpan::Everything),
                (text("90"), text("90")),
            ),
            (None, None, (None, None)),
        ] {
            assert_eq!(day_boxes(kept, hot), boxes);
        }
    }

    #[test]
    fn a_size_picked_by_hand_is_not_replaced_by_the_clusters_answer() {
        let mut engine = ReportedEngine::default();
        engine.report(Some("reported"));
        assert_eq!(engine.take(), Some("reported"));
        assert_eq!(engine.take(), None, "shown once");

        let mut before = ReportedEngine::default();
        before.pick();
        before.report(Some("reported"));
        assert_eq!(before.take(), None, "picked before the answer");

        let mut between = ReportedEngine::default();
        between.report(Some("reported"));
        between.pick();
        assert_eq!(between.take(), None, "picked before it was shown");
    }
}
