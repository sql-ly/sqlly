//! Warehouse spend: the price, caps and budget of a connection, what SQLly on
//! this computer spent today, and the ledger from the warehouse's own
//! records. Reading the ledger is billed, so only its button does it.

mod form;
mod words;

use chrono::Utc;
use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Div, Entity, Render, Subscription, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::select::{Select, SelectEvent, SelectState};
use gpui_component::{Disableable as _, IndexPath, Selectable as _};
use sqlly_core::{ConnectionProfile, WarehouseSettings};
use sqlly_datatable::SqllyDataTable;
use sqlly_services::spend::ledger::{self, Ledger, LedgerError, Request};
use sqlly_services::spend::report::{self, By};
use sqlly_services::spend::runs::{self, DayTotal, PastCosts};
use sqlly_services::spend::{
    self, NoEstimate, OverCap, Price, PriceOrigin, SpendBook, SpendRules, Warehouse,
};
use sqlly_services::tool_read::ReadError;

use self::form::Typed;
use self::words::{by_label, cost_text, notes, table};
use super::WorkbenchContext;
use super::kit::{self, CancelOnDrop, Load};
use crate::app::spend_gate::{money_text, price_text, quantity_text, today_text};
use crate::localization;
use crate::theme::Theme;

pub fn build(ctx: WorkbenchContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SpendView::new(ctx, window, cx)).into()
}

/// The text fields of the rules form.
struct Fields {
    price: Entity<InputState>,
    currency: Entity<InputState>,
    region: Entity<InputState>,
    query_cap: Entity<InputState>,
    day_cap: Entity<InputState>,
    budget: Entity<InputState>,
    alerts: Entity<InputState>,
    sample: Entity<InputState>,
}

/// What this computer knows without asking the warehouse.
struct Local {
    today: DayTotal,
    logged: usize,
    ledger_read: Option<chrono::DateTime<Utc>>,
}

struct SpendView {
    ctx: WorkbenchContext,
    profiles: Vec<ConnectionProfile>,
    current: usize,
    connection_select: Entity<SelectState<Vec<String>>>,
    fields: Fields,
    /// The rules on disk plus the choices made in the form and not saved.
    rules: SpendRules,
    /// The settings file could not be read: nothing is shown as unset.
    broken: Option<String>,
    notice: Option<(bool, String)>,
    local: Result<Local, String>,
    request: Request,
    by: By,
    ledger: Load<Ledger>,
    not_kept: Option<String>,
    /// A price the last read found, to put in the form on the next frame.
    found_price: Option<Price>,
    reading: Option<CancelOnDrop>,
    grid: Option<Entity<SqllyDataTable>>,
    _subscription: Subscription,
}

impl SpendView {
    fn new(ctx: WorkbenchContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let profiles: Vec<ConnectionProfile> = ctx
            .connections()
            .into_iter()
            .filter(|p| Warehouse::of(p.database_type).is_some())
            .collect();
        let current = ctx
            .profile
            .as_ref()
            .and_then(|active| profiles.iter().position(|p| p.id == active.id))
            .unwrap_or(0);
        let names: Vec<String> = profiles.iter().map(|p| p.name.clone()).collect();
        let selected = (!names.is_empty()).then(|| IndexPath::new(current));
        let connection_select = cx.new(|cx| SelectState::new(names, selected, window, cx));
        let subscription = cx.subscribe_in(
            &connection_select,
            window,
            |this: &mut Self, select, event: &SelectEvent<Vec<String>>, window, cx| {
                let SelectEvent::Confirm(value) = event;
                let row = select.read(cx).selected_index(cx).map(|ix| ix.row);
                if let (Some(_), Some(row)) = (value, row)
                    && row != this.current
                    && row < this.profiles.len()
                {
                    this.current = row;
                    this.reload(window, cx);
                }
            },
        );
        let input =
            |window: &mut Window, cx: &mut Context<Self>| cx.new(|cx| InputState::new(window, cx));
        let fields = Fields {
            price: input(window, cx),
            currency: input(window, cx),
            region: input(window, cx),
            query_cap: input(window, cx),
            day_cap: input(window, cx),
            budget: input(window, cx),
            alerts: input(window, cx),
            sample: input(window, cx),
        };
        let mut this = Self {
            ctx,
            profiles,
            current,
            connection_select,
            fields,
            rules: SpendRules::default(),
            broken: None,
            notice: None,
            local: Err(String::new()),
            request: Request {
                days: 31,
                mine_only: false,
            },
            by: By::Query,
            ledger: Load::Idle,
            not_kept: None,
            found_price: None,
            reading: None,
            grid: None,
            _subscription: subscription,
        };
        this.reload(window, cx);
        this
    }

    fn profile(&self) -> Option<&ConnectionProfile> {
        self.profiles.get(self.current)
    }

    fn warehouse(&self) -> Option<Warehouse> {
        Warehouse::of(self.profile()?.database_type)
    }

    /// Start over for the selected connection. Reads local files only.
    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.notice = None;
        self.ledger = Load::Idle;
        self.not_kept = None;
        self.found_price = None;
        self.reading = None;
        self.grid = None;
        self.load_rules();
        self.fill(window, cx);
        self.load_local();
        cx.notify();
    }

    fn load_rules(&mut self) {
        let Some(profile) = self.profile().cloned() else {
            return;
        };
        match SpendBook::load() {
            Ok(book) => {
                self.rules = spend::rules_for(&book, &profile);
                self.broken = None;
            }
            Err(error) => {
                self.rules = SpendRules::default();
                self.broken = Some(error.to_string());
            }
        }
    }

    fn load_local(&mut self) {
        let Some(profile) = self.profile() else {
            return;
        };
        let (dir, id) = (spend::data_dir(), profile.id.0);
        let past = PastCosts::load(&dir, id);
        self.local = runs::load(&dir, id)
            .map(|log| Local {
                today: runs::day_total(&log, past.as_ref(), &self.rules, Utc::now().date_naive()),
                logged: log.len(),
                ledger_read: past.map(|p| p.read_at),
            })
            .map_err(|e| e.to_string());
    }

    fn fill(&self, window: &mut Window, cx: &mut Context<Self>) {
        let typed = Typed::of(&self.rules);
        for (field, text) in [
            (&self.fields.price, typed.price),
            (&self.fields.currency, typed.currency),
            (&self.fields.region, typed.region),
            (&self.fields.query_cap, typed.query_cap),
            (&self.fields.day_cap, typed.day_cap),
            (&self.fields.budget, typed.budget),
            (&self.fields.alerts, typed.alerts),
            (&self.fields.sample, typed.sample),
        ] {
            field.update(cx, |state, cx| state.set_value(text, window, cx));
        }
    }

    fn typed(&self, cx: &App) -> Typed {
        let text = |field: &Entity<InputState>| field.read(cx).value().to_string();
        Typed {
            price: text(&self.fields.price),
            currency: text(&self.fields.currency),
            region: text(&self.fields.region),
            query_cap: text(&self.fields.query_cap),
            day_cap: text(&self.fields.day_cap),
            budget: text(&self.fields.budget),
            alerts: text(&self.fields.alerts),
            sample: text(&self.fields.sample),
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(id), Some(warehouse)) = (self.profile().map(|p| p.id.0), self.warehouse()) else {
            return;
        };
        let typed = self.typed(cx);
        let saved = typed
            .rules(&self.rules, warehouse.unit(), Utc::now().date_naive())
            .map_err(localization::text)
            .and_then(|rules| {
                SpendBook::update(id, rules.clone())
                    .map(|()| rules)
                    .map_err(|error| {
                        localization::format(
                            "workbench.spend.form.save_failed",
                            &[("error", error)],
                        )
                    })
            });
        self.notice = Some(match saved {
            Ok(rules) => {
                self.rules = rules;
                self.fill(window, cx);
                self.load_local();
                (true, localization::text("workbench.spend.form.saved"))
            }
            Err(message) => (false, message),
        });
        cx.notify();
    }

    fn list_price(&self) -> Option<Price> {
        match &self.profile()?.warehouse {
            Some(WarehouseSettings::BigQuery(settings)) => {
                Price::bigquery_list(settings.location.as_deref()?)
            }
            _ => None,
        }
    }

    /// Put the list price in the form. Saved like any other change.
    fn use_list_price(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(price) = self.list_price() {
            self.notice = Some((true, price_text(&price)));
            self.put_price(price, window, cx);
        }
    }

    fn put_price(&mut self, price: Price, window: &mut Window, cx: &mut Context<Self>) {
        self.rules.price = Some(price);
        let typed = Typed::of(&self.rules);
        for (field, text) in [
            (&self.fields.price, typed.price),
            (&self.fields.currency, typed.currency),
            (&self.fields.region, typed.region),
        ] {
            field.update(cx, |state, cx| state.set_value(text, window, cx));
        }
        cx.notify();
    }

    fn read_ledger(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile().cloned() else {
            return;
        };
        let executor = self.ctx.services(&profile).queries.clone();
        let (rules, request) = (self.rules.clone(), self.request);
        self.ledger = Load::Loading;
        self.not_kept = None;
        self.grid = None;
        self.reading = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| async move {
                let mut ledger = ledger::read(executor, &profile, &rules, request, &cancel)
                    .await
                    .map_err(|error| match error {
                        LedgerError::Read {
                            error: ReadError::Cancelled,
                            ..
                        } => ReadError::Cancelled,
                        other => ReadError::Failed(other.to_string()),
                    })?;
                let kept = spend::remember(&spend::data_dir(), &profile, &mut ledger);
                Ok((ledger, kept.err().map(|e| e.to_string())))
            },
            |this: &mut Self, result, cx| {
                this.reading = None;
                match result {
                    Ok((ledger, not_kept)) => {
                        let from_account = |price: &Option<Price>| {
                            price
                                .as_ref()
                                .is_none_or(|p| matches!(p.origin, PriceOrigin::Account { .. }))
                        };
                        if from_account(&this.rules.price) && from_account(&ledger.price) {
                            this.found_price = ledger.price.clone();
                        }
                        this.ledger = Load::Ready(ledger);
                        this.not_kept = not_kept;
                        this.load_local();
                        this.regroup(cx);
                    }
                    Err(error) => this.ledger = Load::Error(error),
                }
            },
        ));
        cx.notify();
    }

    fn stop_reading(&mut self, cx: &mut Context<Self>) {
        self.reading = None;
        self.ledger = Load::Error(ReadError::Cancelled);
        cx.notify();
    }

    fn regroup(&mut self, cx: &mut Context<Self>) {
        let table = self.ledger.ready().map(|l| table(l, self.by));
        self.grid = table.and_then(|t| kit::grid(&t, cx));
    }

    /// The statements a read sends, in a query tab. Nothing runs.
    fn show_sql(&mut self, cx: &mut Context<Self>) {
        let Some(profile) = self.profile().cloned() else {
            return;
        };
        match ledger::statements(&profile, &self.rules, self.request) {
            Ok(statements) => {
                let text = statements
                    .iter()
                    .map(|(source, sql)| format!("-- {}\n{sql};\n", source.view()))
                    .collect::<Vec<_>>()
                    .join("\n");
                self.ctx.open_query(
                    &profile,
                    localization::text("workbench.spend.ledger.sql_title"),
                    text,
                    cx,
                );
            }
            Err(error) => {
                self.ledger = Load::Error(ReadError::Failed(error.to_string()));
                cx.notify();
            }
        }
    }

    fn form(&self, warehouse: Warehouse, cx: &mut Context<Self>) -> Div {
        let unit = warehouse.unit().name();
        let bigquery = warehouse == Warehouse::BigQuery;
        let origin = self.rules.price.as_ref().map(price_text);
        section(localization::text("workbench.spend.form.heading"))
            .child(note(origin.unwrap_or_else(|| {
                localization::text("workbench.spend.form.no_price")
            })))
            .child(
                fields_row()
                    .child(field(
                        localization::format("workbench.spend.form.price_label", &[("unit", unit)]),
                        &self.fields.price,
                    ))
                    .child(field(
                        localization::text("workbench.spend.form.currency_label"),
                        &self.fields.currency,
                    ))
                    .child(field(
                        localization::text("workbench.spend.form.region_label"),
                        &self.fields.region,
                    )),
            )
            .child(
                fields_row()
                    .child(field(
                        localization::text("workbench.spend.form.query_cap_label"),
                        &self.fields.query_cap,
                    ))
                    .child(field(
                        localization::text("workbench.spend.form.day_cap_label"),
                        &self.fields.day_cap,
                    ))
                    .child(field(
                        localization::text("workbench.spend.form.budget_label"),
                        &self.fields.budget,
                    ))
                    .child(field(
                        localization::text("workbench.spend.form.alerts_label"),
                        &self.fields.alerts,
                    ))
                    .when(warehouse != Warehouse::Databricks, |row| {
                        row.child(field(
                            localization::text("workbench.spend.form.sample_label"),
                            &self.fields.sample,
                        ))
                    }),
            )
            .child(
                Checkbox::new("spend-block")
                    .checked(self.rules.over_cap == OverCap::Block)
                    .label(localization::text("workbench.spend.form.block_checkbox"))
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.rules.over_cap = if *on { OverCap::Block } else { OverCap::Ask };
                        cx.notify();
                    })),
            )
            .child(
                Checkbox::new("spend-ask-unknown")
                    .checked(self.rules.no_estimate == NoEstimate::Ask)
                    .label(localization::text(
                        "workbench.spend.form.ask_unknown_checkbox",
                    ))
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.rules.no_estimate = if *on {
                            NoEstimate::Ask
                        } else {
                            NoEstimate::Run
                        };
                        cx.notify();
                    })),
            )
            .when(bigquery, |form| {
                form.child(
                    Checkbox::new("spend-slots")
                        .checked(self.rules.pays_for_slots)
                        .label(localization::text("workbench.spend.form.slots_checkbox"))
                        .on_click(cx.listener(|this, on: &bool, _, cx| {
                            this.rules.pays_for_slots = *on;
                            cx.notify();
                        })),
                )
            })
            .child(note(localization::text(match warehouse {
                Warehouse::BigQuery => "workbench.spend.form.about_bigquery",
                Warehouse::Snowflake => "workbench.spend.form.about_snowflake",
                Warehouse::Databricks => "workbench.spend.form.about_databricks",
            })))
            .when(!bigquery, |form| {
                form.child(note(localization::text(
                    "workbench.spend.form.no_history_note",
                )))
            })
            .child(note(localization::text("workbench.spend.form.coverage")))
            .child(
                kit::card_row()
                    .items_center()
                    .child(
                        Button::new("spend-save")
                            .label(localization::text("workbench.spend.form.save_button"))
                            .primary()
                            .on_click(cx.listener(|this, _, window, cx| this.save(window, cx))),
                    )
                    .when(self.list_price().is_some(), |row| {
                        row.child(
                            Button::new("spend-list-price")
                                .label(localization::text("workbench.spend.form.list_price_button"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.use_list_price(window, cx);
                                })),
                        )
                    })
                    .children(self.notice.as_ref().map(|(good, text)| {
                        div()
                            .text_color(if *good {
                                Theme::success()
                            } else {
                                Theme::error()
                            })
                            .child(text.clone())
                    })),
            )
    }

    fn local_section(&self) -> Div {
        let section = section(localization::text("workbench.spend.local.heading"));
        match &self.local {
            Err(error) => section.child(kit::error_block(&ReadError::Failed(error.clone()))),
            Ok(local) if local.logged == 0 => {
                section.child(note(localization::text("workbench.spend.local.empty")))
            }
            Ok(local) => section
                .child(div().child(today_text(&local.today)))
                .child(note(match local.ledger_read {
                    Some(at) => localization::format(
                        "workbench.spend.local.last_read",
                        &[("date", at.date_naive())],
                    ),
                    None => localization::text("workbench.spend.local.never_read"),
                })),
        }
    }

    fn ledger_section(&self, warehouse: Warehouse, cx: &mut Context<Self>) -> Div {
        let loading = self.ledger.is_loading();
        let mut controls = kit::card_row().items_center();
        for days in [7u32, 31, 90] {
            controls = controls.child(
                Button::new(("spend-days", days as usize))
                    .label(localization::format(
                        "workbench.spend.ledger.days_button",
                        &[("days", days)],
                    ))
                    .selected(self.request.days == days)
                    .disabled(loading)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.request.days = days;
                        cx.notify();
                    })),
            );
        }
        if warehouse == Warehouse::BigQuery {
            controls = controls.child(
                Checkbox::new("spend-mine")
                    .checked(self.request.mine_only)
                    .label(localization::text("workbench.spend.ledger.mine_checkbox"))
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.request.mine_only = *on;
                        cx.notify();
                    })),
            );
        }
        controls = controls.child(
            Button::new("spend-show-sql")
                .label(localization::text("workbench.spend.ledger.sql_button"))
                .on_click(cx.listener(|this, _, _, cx| this.show_sql(cx))),
        );
        controls = controls.child(if loading {
            Button::new("spend-stop")
                .label(localization::text("workbench.spend.ledger.stop_button"))
                .on_click(cx.listener(|this, _, _, cx| this.stop_reading(cx)))
        } else {
            Button::new("spend-read")
                .label(localization::text("workbench.spend.ledger.read_button"))
                .primary()
                .on_click(cx.listener(|this, _, _, cx| this.read_ledger(cx)))
        });
        section(localization::text("workbench.spend.ledger.heading"))
            .child(note(localization::text(match warehouse {
                Warehouse::BigQuery => "workbench.spend.ledger.cost_bigquery",
                Warehouse::Snowflake => "workbench.spend.ledger.cost_snowflake",
                Warehouse::Databricks => "workbench.spend.ledger.cost_databricks",
            })))
            .child(controls)
            .child(match &self.ledger {
                Load::Idle => {
                    note(localization::text("workbench.spend.ledger.not_read")).into_any_element()
                }
                Load::Loading => kit::loading(),
                Load::Error(error) => kit::error_block(error),
                Load::Ready(ledger) => self.ledger_body(ledger, cx),
            })
    }

    fn ledger_body(&self, ledger: &Ledger, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let total = report::total(ledger);
        let unit = ledger.warehouse.unit().name();
        let mut cards = kit::card_row().child(kit::card(
            localization::format(
                "workbench.spend.ledger.total_card",
                &[("days", ledger.days)],
            ),
            cost_text(&total),
            Some(format!("{} {unit}", quantity_text(total.quantity))),
            None,
        ));
        if let Some(idle) = total.idle {
            cards = cards.child(kit::card(
                localization::text("workbench.spend.ledger.idle_card"),
                format!("{} {unit}", quantity_text(idle)),
                Some(localization::text("workbench.spend.ledger.idle_note")),
                None,
            ));
        }
        if let Some(budget) = &self.rules.budget {
            let state = report::budget_state(ledger, budget);
            let value = match state.percent {
                Some(percent) if state.at_least => localization::format(
                    "workbench.spend.ledger.budget_at_least",
                    &[("percent", percent)],
                ),
                Some(percent) => format!("{percent}%"),
                None => localization::text("workbench.spend.ledger.no_amount"),
            };
            cards = cards.child(kit::card(
                localization::text("workbench.spend.ledger.budget_card"),
                value,
                state.spent.as_ref().map(money_text),
                state.reached.map(|level| {
                    if level >= 100 {
                        Theme::error()
                    } else {
                        Theme::warning()
                    }
                }),
            ));
        }
        let mut groups = kit::card_row();
        for by in By::ALL {
            groups = groups.child(
                Button::new(("spend-by", by as usize))
                    .label(localization::text(by_label(by)))
                    .selected(self.by == by)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.by = by;
                        this.regroup(cx);
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(cards)
            .children(
                notes(ledger, &total, self.by)
                    .into_iter()
                    .chain(self.not_kept.iter().map(|error| {
                        localization::format("workbench.spend.ledger.not_kept", &[("error", error)])
                    }))
                    .map(note),
            )
            .child(groups)
            .child(match &self.grid {
                Some(grid) if !(ledger.queries.is_empty() && ledger.warehouses.is_empty()) => div()
                    .h(px(s(420.0)))
                    .w_full()
                    .child(grid.clone())
                    .into_any_element(),
                _ => note(localization::text("workbench.spend.ledger.empty")).into_any_element(),
            })
            .into_any_element()
    }
}

impl Render for SpendView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(price) = self.found_price.take() {
            self.put_price(price, window, cx);
        }
        let page = kit::page(
            "spend-surface",
            localization::text("workbench.spend.tab_title"),
            localization::text("workbench.spend.summary"),
        );
        let Some(warehouse) = self.warehouse() else {
            return page.child(note(localization::text("workbench.spend.no_connections")));
        };
        let page = page.child(
            div()
                .max_w(px(Theme::scaled(360.0)))
                .child(Select::new(&self.connection_select).w_full()),
        );
        if let Some(error) = &self.broken {
            return page.child(kit::error_block(&ReadError::Failed(localization::format(
                "workbench.spend.form.settings_unreadable",
                &[("error", error)],
            ))));
        }
        page.child(self.form(warehouse, cx))
            .child(self.local_section())
            .child(self.ledger_section(warehouse, cx))
    }
}

fn section(heading: String) -> Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(8.0)))
        .pt(px(s(10.0)))
        .border_t_1()
        .border_color(Theme::border())
        .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(heading))
}

fn note(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

fn fields_row() -> Div {
    kit::card_row().items_end()
}

fn field(label: String, input: &Entity<InputState>) -> Div {
    let s = Theme::scaled;
    div()
        .w(px(s(170.0)))
        .flex()
        .flex_col()
        .gap(px(s(3.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(Input::new(input))
}
