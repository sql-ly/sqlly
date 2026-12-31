//! The pages of the Cost section. Each states what it assumes, and shows a
//! figure as unknown when an input or a price behind it is.

use gpui::prelude::*;
use gpui::{AnyElement, ClipboardItem, Context, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_kusto::RawTable;
use sqlly_kusto::cost::{
    self, AzTarget, Billing, CostExportQuery, CpuBy, Decimal, Estimate, FREE_LIMITS, FabricInputs,
    Family, Inputs, Kept, Line, LineKind, LineUnit, ManualKey, PriceSource, Total,
};

use super::{CostView, Field, Page, form, heading, note};
use crate::kusto_studio::kit::{self, Load};
use crate::localization;
use crate::theme::Theme;

fn number_column(name: String) -> ResultColumn {
    column(name, "real")
}

fn text_column(name: String) -> ResultColumn {
    column(name, "string")
}

fn column(name: String, data_type: &str) -> ResultColumn {
    ResultColumn {
        name,
        data_type: data_type.to_string(),
        nullable: true,
    }
}

/// A figure for a grid, rounded to two places; "unknown" when there is none.
fn cell(amount: Option<Decimal>) -> CellValue {
    match amount {
        Some(amount) => CellValue::F64((amount.to_display() * 100.0).round() / 100.0),
        None => CellValue::String(localization::text("kusto_studio.cost.shared.unknown_cell")),
    }
}

fn count_cell(count: Option<u64>) -> CellValue {
    count
        .and_then(|n| i64::try_from(n).ok())
        .map_or_else(|| cell(None), CellValue::I64)
}

fn rows_table(columns: Vec<ResultColumn>, rows: Vec<Vec<CellValue>>) -> RawTable {
    RawTable {
        columns,
        rows,
        truncated: false,
    }
}

fn gigabytes(amount: Option<Decimal>) -> String {
    match amount {
        Some(gb) => localization::format(
            "kusto_studio.cost.shared.gigabytes",
            &[("amount", localization::decimal(gb.to_display(), 1))],
        ),
        None => localization::text("kusto_studio.cost.shared.unknown_size"),
    }
}

fn count_or_unknown(count: Option<u64>) -> String {
    count.map_or_else(
        || localization::text("kusto_studio.cost.shared.unknown_count"),
        localization::count,
    )
}

fn line_name(kind: LineKind) -> String {
    localization::text(match kind {
        LineKind::Engine => "kusto_studio.cost.lines.engine",
        LineKind::DataManagement => "kusto_studio.cost.lines.data_management",
        LineKind::PremiumDisk => "kusto_studio.cost.lines.premium_disk",
        LineKind::Markup => "kusto_studio.cost.lines.markup",
        LineKind::Storage => "kusto_studio.cost.lines.storage",
        LineKind::Operations => "kusto_studio.cost.lines.operations",
        LineKind::Egress => "kusto_studio.cost.lines.egress",
    })
}

fn price_field(kind: LineKind) -> Field {
    Field::Price(match kind {
        LineKind::Engine => ManualKey::EngineHour,
        LineKind::DataManagement => ManualKey::DataManagementHour,
        LineKind::PremiumDisk => ManualKey::PremiumDiskNodeMonth,
        LineKind::Markup => ManualKey::MarkupCoreHour,
        LineKind::Storage => ManualKey::StorageGbMonth,
        LineKind::Operations => ManualKey::OperationsTenThousand,
        LineKind::Egress => ManualKey::EgressGb,
    })
}

fn quantity_text(line: &Line) -> String {
    let Some(quantity) = line.quantity else {
        return localization::text("kusto_studio.cost.shared.unknown_quantity");
    };
    let amount = localization::decimal(quantity.to_display(), 1);
    localization::format(
        match line.unit {
            LineUnit::NodeHours => "kusto_studio.cost.units.node_hours",
            LineUnit::CoreHours => "kusto_studio.cost.units.core_hours",
            LineUnit::NodeMonths => "kusto_studio.cost.units.node_months",
            LineUnit::GbMonths => "kusto_studio.cost.units.gb_months",
            LineUnit::TenThousand => "kusto_studio.cost.units.ten_thousand",
            LineUnit::Gb => "kusto_studio.cost.units.gb",
        },
        &[("amount", amount)],
    )
}

fn warn(text: String) -> AnyElement {
    note(text, Theme::warning()).into_any_element()
}

fn dim(text: String) -> AnyElement {
    note(text, Theme::text_dim()).into_any_element()
}

impl CostView {
    pub(super) fn body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let inputs = self.inputs(cx);
        let prices = self.price_source(cx);
        match self.page {
            Page::Free => return self.free_page(cx),
            Page::Exports => return self.exports_page(cx),
            Page::Logs => return self.logs_page(&prices, cx),
            Page::Estimate => return self.estimate_page(inputs.as_ref(), &prices, cx),
            _ => {}
        }
        // These build on the estimate's inputs, edited on its page.
        let Some(inputs) = inputs else {
            return warn(localization::text("kusto_studio.cost.shared.fix_inputs"));
        };
        match self.page {
            Page::HotCache => self.hot_page(&inputs, &prices, cx),
            Page::Sizes => self.sizes_page(&inputs, &prices, cx),
            Page::Savings => self.savings_page(&inputs, &prices, cx),
            Page::Usage => self.usage_page(&inputs, &prices, cx),
            _ => self.fabric_page(&inputs, &prices, cx),
        }
    }

    fn column() -> gpui::Div {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .child(dim(localization::text(
                "kusto_studio.cost.shared.estimate_note",
            )))
    }

    /// A total as a card. An incomplete one shows what it lacks and is never
    /// presented as the whole.
    fn total_card(&self, label: String, total: &Total, cx: &Context<Self>) -> gpui::Div {
        if total.missing.is_empty() {
            return kit::card(label, self.money(Some(total.known), cx), None, None);
        }
        let names: Vec<String> = total.missing.iter().map(|k| line_name(*k)).collect();
        kit::card(
            label,
            localization::format(
                "kusto_studio.cost.shared.at_least",
                &[("amount", self.money(Some(total.known), cx))],
            ),
            Some(localization::format(
                "kusto_studio.cost.shared.incomplete",
                &[("items", names.join(", "))],
            )),
            Some(Theme::warning()),
        )
    }

    // ---- estimate ----------------------------------------------------------

    fn estimate_page(
        &mut self,
        inputs: Option<&Inputs>,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut page = Self::column();
        if let Some(inputs) = inputs {
            let estimate = cost::estimate(inputs, prices);
            page = page
                .child(
                    kit::card_row()
                        .child(self.total_card(
                            localization::text("kusto_studio.cost.estimate.total_card"),
                            &estimate.total(),
                            cx,
                        ))
                        .child(self.total_card(
                            localization::text("kusto_studio.cost.estimate.compute_card"),
                            &estimate.compute(),
                            cx,
                        ))
                        .child(self.total_card(
                            localization::text("kusto_studio.cost.estimate.storage_card"),
                            &estimate.storage(),
                            cx,
                        )),
                )
                .child(self.lines(&estimate, cx))
                .child(dim(localization::text(
                    "kusto_studio.cost.estimate.not_counted",
                )))
                .child(dim(localization::text(
                    "kusto_studio.cost.estimate.kept_after_retention",
                )));
        } else {
            page = page.child(warn(localization::text(
                "kusto_studio.cost.estimate.fix_inputs",
            )));
        }
        page.child(heading(localization::text(
            "kusto_studio.cost.estimate.inputs_heading",
        )))
        .child(self.cluster_form(cx))
        .child(self.data_form(cx))
        .child(self.cluster_facts(cx))
        .into_any_element()
    }

    fn lines(&self, estimate: &Estimate, cx: &Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let row = |name: AnyElement,
                   quantity: AnyElement,
                   price: AnyElement,
                   typed: AnyElement,
                   amount: AnyElement| {
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(10.0)))
                .py(px(s(3.0)))
                .border_b_1()
                .border_color(Theme::border())
                .child(div().w(px(s(200.0))).child(name))
                .child(div().w(px(s(170.0))).child(quantity))
                .child(div().w(px(s(150.0))).child(price))
                .child(div().w(px(s(110.0))).child(typed))
                .child(div().w(px(s(140.0))).child(amount))
        };
        let mut table = div().flex().flex_col().child(row(
            dim(localization::text("kusto_studio.cost.estimate.item_column")),
            dim(localization::text(
                "kusto_studio.cost.estimate.quantity_column",
            )),
            dim(localization::text(
                "kusto_studio.cost.estimate.price_column",
            )),
            dim(localization::text(
                "kusto_studio.cost.estimate.own_price_column",
            )),
            dim(localization::text(
                "kusto_studio.cost.estimate.month_column",
            )),
        ));
        for line in &estimate.lines {
            let price = match &line.price {
                Some(price) => {
                    let at = price.price_at(line.quantity.unwrap_or_default());
                    let text = format!(
                        "{} {}",
                        localization::decimal(at.to_display(), at.places().min(6)),
                        self.currency(cx)
                    );
                    if line.typed {
                        localization::format(
                            "kusto_studio.cost.estimate.typed_price",
                            &[("price", text)],
                        )
                    } else if price.is_flat() {
                        text
                    } else {
                        localization::format(
                            "kusto_studio.cost.estimate.stepped_price",
                            &[("price", text)],
                        )
                    }
                }
                None => localization::text("kusto_studio.cost.estimate.unknown_price"),
            };
            let input = self
                .fields
                .get(&price_field(line.kind))
                .map(|input| Input::new(input).xsmall());
            table = table.child(row(
                line_name(line.kind).into_any_element(),
                quantity_text(line).into_any_element(),
                price.into_any_element(),
                div().children(input).into_any_element(),
                self.money(line.amount, cx).into_any_element(),
            ));
        }
        table.into_any_element()
    }

    fn cluster_form(&self, cx: &mut Context<Self>) -> AnyElement {
        let dev = self.dev_test;
        let mut fields = form();
        if !dev {
            fields = fields
                .child(Self::select(
                    localization::text("kusto_studio.cost.estimate.engine_label"),
                    &self.engine,
                    false,
                ))
                .child(self.input(
                    localization::text("kusto_studio.cost.estimate.engine_nodes_label"),
                    Field::EngineNodes,
                    cx,
                ));
        }
        fields = fields.child(Self::select(
            localization::text("kusto_studio.cost.estimate.data_management_label"),
            &self.data_management,
            false,
        ));
        if !dev {
            fields = fields.child(self.input(
                localization::text("kusto_studio.cost.estimate.data_management_nodes_label"),
                Field::DataManagementNodes,
                cx,
            ));
        }
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(
                fields
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.hours_label"),
                        Field::Hours,
                        cx,
                    ))
                    .child(Self::select(
                        localization::text("kusto_studio.cost.estimate.vm_billing_label"),
                        &self.vm_billing,
                        false,
                    ))
                    .child(Self::select(
                        localization::text("kusto_studio.cost.estimate.markup_billing_label"),
                        &self.markup_billing,
                        dev,
                    )),
            )
            .child(
                Checkbox::new("kusto-cost-dev")
                    .small()
                    .label(localization::text("kusto_studio.cost.estimate.dev_label"))
                    .checked(dev)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.dev_test = *checked;
                        cx.notify();
                    })),
            )
            .child(dim(localization::text(
                "kusto_studio.cost.estimate.size_note",
            )))
            .into_any_element()
    }

    fn data_form(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .child(
                form()
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.gb_per_day_label"),
                        Field::GbPerDay,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.compression_label"),
                        Field::Compression,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.hot_days_label"),
                        Field::HotDays,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.retention_label"),
                        Field::RetentionDays,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.operations_label"),
                        Field::Operations,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.estimate.egress_label"),
                        Field::EgressGb,
                        cx,
                    )),
            )
            .child(
                Checkbox::new("kusto-cost-zrs")
                    .small()
                    .label(localization::text("kusto_studio.cost.estimate.zones_label"))
                    .checked(self.zone_redundant)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.zone_redundant = *checked;
                        cx.notify();
                    })),
            )
            .into_any_element()
    }

    /// What was read from the cluster, and the button that measures daily
    /// ingestion, which has to list every extent.
    fn cluster_facts(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let largest = self
            .tables
            .ready()
            .and_then(|(tables, _)| tables.iter().max_by_key(|t| t.stored))
            .map(|t| {
                (
                    t.name.clone(),
                    cost::retention(t.retention_policy.as_deref()),
                    cost::hot_span(t.caching_policy.as_deref()),
                )
            });
        let extents = self.databases.ready().and_then(|(databases, truncated)| {
            databases
                .iter()
                .try_fold(0_u64, |sum, db| sum.checked_add(db.extents?))
                .filter(|_| !truncated)
        });
        let mut facts = div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(heading(localization::text(
                "kusto_studio.cost.estimate.cluster_heading",
            )))
            .child(
                kit::card_row()
                    .child(kit::card(
                        localization::text("kusto_studio.cost.estimate.stored_now_card"),
                        gigabytes(self.cluster_stored_gb()),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.estimate.hot_now_card"),
                        gigabytes(self.cluster_hot_gb()),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.estimate.extents_card"),
                        count_or_unknown(extents),
                        None,
                        None,
                    )),
            );
        for error in [
            load_error(&self.nodes),
            load_error(&self.databases),
            load_error(&self.tables),
            load_error(&self.ingestion),
        ]
        .into_iter()
        .flatten()
        {
            facts = facts.child(error);
        }
        if let Some((table, kept, hot)) = largest {
            let key = if kept.is_some() && hot.is_some() {
                "kusto_studio.cost.estimate.policy_note"
            } else {
                "kusto_studio.cost.estimate.policy_unread"
            };
            facts = facts.child(dim(localization::format(
                key,
                &[("table_name", table.clone())],
            )));
            if kept == Some(Kept::Forever) && self.is_unlimited(Field::RetentionDays, cx) {
                facts = facts.child(warn(localization::format(
                    "kusto_studio.cost.estimate.no_limit_note",
                    &[("table_name", table)],
                )));
            }
        }
        // Not knowing the count is no reason to call it small.
        if extents.is_none_or(|n| n > cost::LARGE_EXTENT_COUNT) {
            facts = facts.child(warn(localization::text(
                "kusto_studio.cost.estimate.many_extents",
            )));
        }
        facts
            .child(
                div().flex().child(
                    Button::new("kusto-cost-measure")
                        .small()
                        .disabled(self.ingestion.is_loading())
                        .label(localization::text(
                            "kusto_studio.cost.estimate.measure_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.measure_ingestion(cx))),
                ),
            )
            .child(dim(localization::text(
                "kusto_studio.cost.estimate.measure_note",
            )))
            .into_any_element()
    }

    // ---- hot cache ---------------------------------------------------------

    fn hot_page(
        &mut self,
        inputs: &Inputs,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let table = self.scope_table(cx);
        let database = self.ctx.database();
        let days = self.whole(Field::WhatIfDays, cx);
        let sku = inputs.engine;
        let cluster_hot = self.cluster_hot_gb();
        let scope_hot = match &table {
            Some(name) => self
                .tables
                .ready()
                .and_then(|(tables, _)| tables.iter().find(|t| t.name == *name)?.hot),
            None => self
                .databases
                .ready()
                .and_then(|(all, _)| all.iter().find(|d| d.name == database)?.hot),
        }
        .map(cost::bytes_to_gb);
        // A partial profile would make the new window look smaller than it is.
        let window_gb = self
            .ages
            .ready()
            .filter(|profile| !profile.partial)
            .and_then(|profile| Some(profile.hot_gb(days?)));
        let after = cluster_hot
            .zip(scope_hot)
            .zip(window_gb)
            .and_then(|((cluster, scope), window)| cluster.less(scope).plus(window));
        let nodes_now = cluster_hot.and_then(|gb| cost::nodes_for_cache(gb, sku));
        let nodes_after = after.and_then(|gb| cost::nodes_for_cache(gb, sku));
        let node_month = cost::node_month(inputs, prices);
        let share = |gb: Option<Decimal>| {
            gb.and_then(|gb| cost::cache_utilization(gb, inputs.engine_nodes, sku))
        };
        let percent = |used: Option<Decimal>| match used {
            Some(used) => localization::format(
                "kusto_studio.cost.hot.percent",
                &[("percent", localization::decimal(used.to_display(), 0))],
            ),
            None => localization::text("kusto_studio.cost.hot.unknown_percent"),
        };
        let over = |used: Option<Decimal>| {
            used.is_some_and(|u| u > Decimal::whole(100))
                .then(Theme::warning)
        };
        let difference = nodes_now.zip(nodes_after).and_then(|(now, after)| {
            let amount = node_month?.times(Decimal::whole(now.abs_diff(after)))?;
            Some((now, after, amount))
        });
        let verdict = match difference {
            None => dim(localization::text("kusto_studio.cost.hot.needs_measure")),
            Some((now, after, _)) if now == after => {
                dim(localization::text("kusto_studio.cost.hot.no_change"))
            }
            Some((now, after, amount)) => {
                let key = if after < now {
                    "kusto_studio.cost.hot.saves"
                } else {
                    "kusto_studio.cost.hot.adds"
                };
                localization::format(
                    key,
                    &[
                        ("amount", self.money(Some(amount), cx)),
                        ("before", localization::count(now)),
                        ("after", localization::count(after)),
                    ],
                )
                .into_any_element()
            }
        };
        let status = match &self.ages {
            Load::Idle => None,
            Load::Loading => Some(kit::loading()),
            Load::Error(error) => Some(kit::error_block(error)),
            Load::Ready(profile) if profile.partial => {
                Some(warn(localization::text("kusto_studio.cost.hot.partial")))
            }
            Load::Ready(_) => None,
        };
        let script_table = table.clone();
        Self::column()
            .child(dim(localization::text("kusto_studio.cost.hot.explain")))
            .child(
                form()
                    .child(Self::select(
                        localization::text("kusto_studio.cost.hot.scope_label"),
                        &self.scope,
                        false,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.hot.days_label"),
                        Field::WhatIfDays,
                        cx,
                    ))
                    .child(kit::beside_boxes(
                        Button::new("kusto-cost-ages")
                            .small()
                            .primary()
                            .disabled(self.ages.is_loading())
                            .label(localization::text("kusto_studio.cost.hot.measure_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.measure_ages(cx))),
                    ))
                    .child(kit::beside_boxes(
                        Button::new("kusto-cost-hot-script")
                            .small()
                            .disabled(days.is_none())
                            .label(localization::text("kusto_studio.cost.hot.script_button"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let Some(days) = this.whole(Field::WhatIfDays, cx) else {
                                    return;
                                };
                                let script = cost::hot_window_script(
                                    &this.ctx.database(),
                                    script_table.as_deref(),
                                    days,
                                );
                                let title =
                                    localization::text("kusto_studio.cost.hot.script_title");
                                this.ctx.open_kql(title, script, cx);
                            })),
                    )),
            )
            .children(status)
            .child(
                kit::card_row()
                    .child(kit::card(
                        localization::text("kusto_studio.cost.hot.now_card"),
                        gigabytes(cluster_hot),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.hot.after_card"),
                        gigabytes(after),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.hot.used_now_card"),
                        percent(share(cluster_hot)),
                        None,
                        over(share(cluster_hot)),
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.hot.used_after_card"),
                        percent(share(after)),
                        None,
                        over(share(after)),
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.hot.node_card"),
                        self.money(node_month, cx),
                        None,
                        None,
                    )),
            )
            .child(verdict)
            .child(dim(localization::text("kusto_studio.cost.hot.assumes")))
            .into_any_element()
    }

    // ---- sizes -------------------------------------------------------------

    fn sizes_page(
        &mut self,
        inputs: &Inputs,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let measured = self.cluster_hot_gb();
        let hot = measured.or_else(|| inputs.hot_gb());
        let cores = self.whole(Field::MinCores, cx);
        let grid = hot.zip(cores).map(|(hot, cores)| {
            let currency = self.currency(cx);
            let columns = vec![
                text_column(localization::text("kusto_studio.cost.sizes.size_column")),
                text_column(localization::text("kusto_studio.cost.sizes.kind_column")),
                number_column(localization::text("kusto_studio.cost.sizes.cores_column")),
                number_column(localization::text("kusto_studio.cost.sizes.cache_column")),
                number_column(localization::text("kusto_studio.cost.sizes.nodes_column")),
                number_column(localization::format(
                    "kusto_studio.cost.sizes.pay_as_you_go_column",
                    &[("currency", currency.as_str())],
                )),
                number_column(localization::format(
                    "kusto_studio.cost.sizes.one_year_column",
                    &[("currency", currency.as_str())],
                )),
                number_column(localization::format(
                    "kusto_studio.cost.sizes.three_years_column",
                    &[("currency", currency.as_str())],
                )),
            ];
            let rows = cost::sku_options(hot, cores, inputs, prices)
                .into_iter()
                .map(|option| {
                    let kind = localization::text(match option.sku.family {
                        Family::Compute => "kusto_studio.cost.sizes.compute_kind",
                        Family::Storage => "kusto_studio.cost.sizes.storage_kind",
                    });
                    vec![
                        CellValue::String(option.sku.name.to_string()),
                        CellValue::String(kind),
                        count_cell(Some(option.sku.cores)),
                        cell(option.sku.cache_gb()),
                        count_cell(option.nodes),
                        cell(option.month[0]),
                        cell(option.month[1]),
                        cell(option.month[2]),
                    ]
                })
                .collect();
            self.grid("sizes", rows_table(columns, rows), cx)
        });
        let basis = localization::format(
            if measured.is_some() {
                "kusto_studio.cost.sizes.measured_basis"
            } else {
                "kusto_studio.cost.sizes.input_basis"
            },
            &[("size", gigabytes(hot))],
        );
        Self::column()
            .child(form().child(self.input(
                localization::text("kusto_studio.cost.sizes.cores_label"),
                Field::MinCores,
                cx,
            )))
            .child(basis)
            .children(grid)
            .child(dim(localization::text("kusto_studio.cost.sizes.assumes")))
            .into_any_element()
    }

    // ---- savings -----------------------------------------------------------

    fn savings_page(
        &mut self,
        inputs: &Inputs,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let reserved = inputs.vm_billing != Billing::PayAsYouGo
            || (!inputs.dev_test && inputs.markup_billing != Billing::PayAsYouGo);
        let full = Inputs {
            hours: Decimal::whole(cost::HOURS_PER_MONTH),
            ..inputs.clone()
        };
        let compute = cost::estimate(&full, prices).compute().complete();
        let stopped = compute
            .zip(self.number(Field::HoursPerDay, cx))
            .zip(self.number(Field::DaysPerWeek, cx))
            .and_then(|((compute, hours), days)| cost::stopped_saving(compute, hours, days))
            .filter(|_| !reserved);
        let scaled = cost::node_month(inputs, prices)
            .zip(self.number(Field::AverageNodes, cx))
            .and_then(|(month, average)| {
                cost::autoscale_saving(month, inputs.engine_nodes, average)
            })
            .filter(|_| !reserved);
        let limits = self
            .whole(Field::MinNodes, cx)
            .zip(self.whole(Field::MaxNodes, cx))
            .filter(|(min, max)| *min >= 2 && min <= max);
        let target = AzTarget::of_server(
            &self.ctx.profile.server,
            &self.text(Field::ResourceGroup, cx),
        );
        let mut page = Self::column();
        if reserved {
            page = page.child(warn(localization::text(
                "kusto_studio.cost.savings.reserved",
            )));
        }
        page = page
            .child(heading(localization::text(
                "kusto_studio.cost.savings.stop_heading",
            )))
            .child(
                form()
                    .child(self.input(
                        localization::text("kusto_studio.cost.savings.hours_label"),
                        Field::HoursPerDay,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.savings.days_label"),
                        Field::DaysPerWeek,
                        cx,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.savings.stop_card"),
                        self.money(stopped, cx),
                        None,
                        None,
                    )),
            )
            .child(dim(localization::text(
                "kusto_studio.cost.savings.stop_note",
            )))
            .child(heading(localization::text(
                "kusto_studio.cost.savings.scale_heading",
            )))
            .child(
                form()
                    .child(self.input(
                        localization::text("kusto_studio.cost.savings.min_label"),
                        Field::MinNodes,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.savings.max_label"),
                        Field::MaxNodes,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.savings.average_label"),
                        Field::AverageNodes,
                        cx,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.cost.savings.scale_card"),
                        self.money(scaled, cx),
                        None,
                        None,
                    )),
            )
            .child(dim(localization::text(
                "kusto_studio.cost.savings.scale_note",
            )))
            .child(heading(localization::text(
                "kusto_studio.cost.savings.script_heading",
            )))
            .child(dim(localization::text(
                "kusto_studio.cost.savings.script_note",
            )))
            .child(form().child(self.input(
                localization::text("kusto_studio.cost.savings.group_label"),
                Field::ResourceGroup,
                cx,
            )))
            .child(
                Checkbox::new("kusto-cost-autostop")
                    .small()
                    .label(localization::text(
                        "kusto_studio.cost.savings.autostop_label",
                    ))
                    .checked(self.autostop)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.autostop = *checked;
                        cx.notify();
                    })),
            );
        let Some(target) = target else {
            return page
                .child(warn(localization::text(
                    "kusto_studio.cost.savings.bad_target",
                )))
                .into_any_element();
        };
        page = page
            .child(script(
                "kusto-cost-script-stop",
                localization::text("kusto_studio.cost.savings.stop_script"),
                cost::start_stop_script(&target),
            ))
            .child(script(
                "kusto-cost-script-autostop",
                localization::text("kusto_studio.cost.savings.autostop_script"),
                cost::autostop_script(&target, self.autostop),
            ));
        match limits.and_then(|(min, max)| cost::autoscale_script(&target, min, max)) {
            Some(text) => {
                page = page.child(script(
                    "kusto-cost-script-scale",
                    localization::text("kusto_studio.cost.savings.scale_script"),
                    text,
                ));
            }
            None => {
                page = page.child(warn(localization::text(
                    "kusto_studio.cost.savings.bad_limits",
                )));
            }
        }
        if !inputs.dev_test {
            page = page
                .child(script(
                    "kusto-cost-script-size",
                    localization::text("kusto_studio.cost.savings.size_script"),
                    cost::resize_script(&target, inputs.engine, inputs.engine_nodes),
                ))
                .child(warn(localization::text(
                    "kusto_studio.cost.savings.size_note",
                )));
        }
        page.child(script(
            "kusto-cost-script-arm",
            localization::text("kusto_studio.cost.savings.arm_script"),
            cost::arm_fragment(&target, self.autostop, limits),
        ))
        .into_any_element()
    }

    // ---- who uses it -------------------------------------------------------

    fn usage_page(
        &mut self,
        inputs: &Inputs,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let database = self.ctx.database();
        let currency = self.currency(cx);
        // What is stored now, at the storage price: not the estimate's own
        // storage line, which is what retention will grow to.
        let stored = self.cluster_stored_gb();
        let storage = stored.and_then(|gb| {
            let typed = prices.typed.get(&ManualKey::StorageGbMonth);
            match typed {
                Some(price) => gb.times(*price),
                None => prices
                    .book
                    .as_ref()?
                    .storage(inputs.zone_redundant)?
                    .amount(gb),
            }
        });
        let mut page = Self::column()
            .child(warn(localization::text(
                "kusto_studio.cost.usage.allocation",
            )))
            .child(heading(localization::text(
                "kusto_studio.cost.usage.databases_heading",
            )));
        let mut database_cost = None;
        let databases = match &self.databases {
            Load::Ready((databases, truncated)) => {
                let weights: Option<Vec<u64>> = databases.iter().map(|d| d.stored).collect();
                let parts = storage
                    .zip(weights.filter(|_| !truncated))
                    .and_then(|(amount, weights)| cost::split(amount, &weights));
                let part = |i: usize| parts.as_ref().and_then(|p| p.get(i).copied());
                database_cost = databases
                    .iter()
                    .position(|d| d.name == database)
                    .and_then(part);
                let columns = vec![
                    text_column(localization::text(
                        "kusto_studio.cost.usage.database_column",
                    )),
                    number_column(localization::text("kusto_studio.cost.usage.stored_column")),
                    number_column(localization::text("kusto_studio.cost.usage.hot_column")),
                    number_column(localization::format(
                        "kusto_studio.cost.usage.storage_cost_column",
                        &[("currency", currency.as_str())],
                    )),
                ];
                let rows = databases
                    .iter()
                    .enumerate()
                    .map(|(i, d)| {
                        vec![
                            CellValue::String(d.name.clone()),
                            cell(d.stored.map(cost::bytes_to_gb)),
                            cell(d.hot.map(cost::bytes_to_gb)),
                            cell(part(i)),
                        ]
                    })
                    .collect();
                Ok(rows_table(columns, rows))
            }
            other => Err(load_state(other)),
        };
        page = page.child(match databases {
            Ok(table) => self.grid("databases", table, cx),
            Err(state) => state,
        });
        page = page.child(heading(localization::format(
            "kusto_studio.cost.usage.tables_heading",
            &[("database_name", database)],
        )));
        let tables = match &self.tables {
            Load::Ready((tables, truncated)) => {
                let weights: Option<Vec<u64>> = tables.iter().map(|t| t.stored).collect();
                let parts = database_cost
                    .zip(weights.filter(|_| !truncated))
                    .and_then(|(amount, weights)| cost::split(amount, &weights));
                let columns = vec![
                    text_column(localization::text("kusto_studio.cost.usage.table_column")),
                    number_column(localization::text(
                        "kusto_studio.cost.usage.table_stored_column",
                    )),
                    number_column(localization::text(
                        "kusto_studio.cost.usage.table_hot_column",
                    )),
                    number_column(localization::format(
                        "kusto_studio.cost.usage.table_cost_column",
                        &[("currency", currency.as_str())],
                    )),
                ];
                let rows = tables
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        vec![
                            CellValue::String(t.name.clone()),
                            cell(t.stored.map(cost::bytes_to_gb)),
                            cell(t.hot.map(cost::bytes_to_gb)),
                            cell(parts.as_ref().and_then(|p| p.get(i).copied())),
                        ]
                    })
                    .collect();
                Ok(rows_table(columns, rows))
            }
            other => Err(load_state(other)),
        };
        page = page.child(match tables {
            Ok(table) => self.grid("tables", table, cx),
            Err(state) => state,
        });
        page.child(self.cpu_split(inputs, prices, cx))
            .into_any_element()
    }

    fn cpu_split(
        &mut self,
        inputs: &Inputs,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let compute = cost::estimate(inputs, prices).compute().complete();
        let currency = self.currency(cx);
        let mut buttons = div().flex().flex_row().gap(px(Theme::scaled(6.0)));
        for (i, by) in CpuBy::ALL.into_iter().enumerate() {
            buttons = buttons.child(
                Button::new(("kusto-cost-cpu", i))
                    .small()
                    .selected(by == self.cpu_by)
                    .label(localization::text(match by {
                        CpuBy::Application => "kusto_studio.cost.usage.by_application",
                        CpuBy::User => "kusto_studio.cost.usage.by_user",
                        CpuBy::Database => "kusto_studio.cost.usage.by_database",
                        CpuBy::WorkloadGroup => "kusto_studio.cost.usage.by_workload_group",
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| this.read_cpu(by, cx))),
            );
        }
        let mut cut_short = false;
        let content = match &self.cpu {
            Load::Ready(None) => Err(warn(localization::text(
                "kusto_studio.cost.usage.cpu_unreadable",
            ))),
            Load::Ready(Some((shares, truncated))) => {
                cut_short = *truncated;
                let weights: Vec<u64> = shares.iter().map(|s| s.cpu_ms).collect();
                // Shares of a list that was cut would be too large.
                let split = |amount: Option<Decimal>| {
                    amount
                        .filter(|_| !truncated)
                        .and_then(|amount| cost::split(amount, &weights))
                };
                let costs = split(compute);
                let percents = split(Some(Decimal::whole(100)));
                let part = |parts: &Option<Vec<Decimal>>, i: usize| {
                    parts.as_ref().and_then(|p| p.get(i).copied())
                };
                let columns = vec![
                    text_column(localization::text("kusto_studio.cost.usage.name_column")),
                    number_column(localization::text("kusto_studio.cost.usage.runs_column")),
                    number_column(localization::text("kusto_studio.cost.usage.cpu_column")),
                    number_column(localization::text("kusto_studio.cost.usage.share_column")),
                    number_column(localization::format(
                        "kusto_studio.cost.usage.cpu_cost_column",
                        &[("currency", currency.as_str())],
                    )),
                ];
                let rows = shares
                    .iter()
                    .enumerate()
                    .map(|(i, share)| {
                        let name = if share.name.is_empty() {
                            localization::text("kusto_studio.cost.usage.no_name")
                        } else {
                            share.name.clone()
                        };
                        let seconds = Decimal::whole(share.cpu_ms).over(Decimal::whole(1_000));
                        vec![
                            CellValue::String(name),
                            share.runs.map_or_else(|| cell(None), CellValue::I64),
                            cell(seconds),
                            cell(part(&percents, i)),
                            cell(part(&costs, i)),
                        ]
                    })
                    .collect();
                Ok(rows_table(columns, rows))
            }
            other => Err(load_state(other)),
        };
        let content = match content {
            Ok(table) => self.grid("cpu", table, cx),
            Err(state) => state,
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(heading(localization::text(
                "kusto_studio.cost.usage.cpu_heading",
            )))
            .child(buttons)
            .child(content)
            .when(cut_short, |d| {
                d.child(warn(localization::text(
                    "kusto_studio.cost.usage.cpu_truncated",
                )))
            })
            .child(dim(localization::text("kusto_studio.cost.usage.cpu_note")))
            .into_any_element()
    }

    // ---- Fabric ------------------------------------------------------------

    fn fabric_page(
        &mut self,
        inputs: &Inputs,
        prices: &PriceSource,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let page =
            Self::column().child(dim(localization::text("kusto_studio.cost.fabric.explain")));
        let sizes = self
            .cluster_stored_gb()
            .or_else(|| inputs.stored_gb())
            .zip(self.cluster_hot_gb().or_else(|| inputs.hot_gb()));
        let (Some(book), Some((stored_gb, hot_gb))) = (prices.book.as_ref(), sizes) else {
            return page
                .child(warn(localization::text(
                    "kusto_studio.cost.fabric.needs_prices",
                )))
                .into_any_element();
        };
        let costs = cost::fabric_costs(
            &FabricInputs {
                stored_gb,
                hot_gb,
                hours: inputs.hours,
            },
            book,
        );
        let total = cost::estimate(inputs, prices).total();
        let same_money = total.complete().and_then(|total| {
            costs
                .iter()
                .rev()
                .find(|c| c.pay_as_you_go.is_some_and(|cost| cost <= total))
                .map(|c| format!("F{}", c.units))
        });
        let currency = self.currency(cx);
        let columns = vec![
            text_column(localization::text("kusto_studio.cost.fabric.sku_column")),
            number_column(localization::text("kusto_studio.cost.fabric.units_column")),
            number_column(localization::format(
                "kusto_studio.cost.fabric.pay_as_you_go_column",
                &[("currency", currency.as_str())],
            )),
            number_column(localization::format(
                "kusto_studio.cost.fabric.one_year_column",
                &[("currency", currency.as_str())],
            )),
            number_column(localization::format(
                "kusto_studio.cost.fabric.three_years_column",
                &[("currency", currency.as_str())],
            )),
        ];
        let rows = costs
            .iter()
            .map(|c| {
                vec![
                    CellValue::String(format!("F{}", c.units)),
                    count_cell(Some(c.units)),
                    cell(c.pay_as_you_go),
                    cell(c.one_year),
                    cell(c.three_years),
                ]
            })
            .collect();
        let grid = self.grid("fabric", rows_table(columns, rows), cx);
        page.child(
            kit::card_row()
                .child(self.total_card(
                    localization::text("kusto_studio.cost.fabric.cluster_card"),
                    &total,
                    cx,
                ))
                .child(kit::card(
                    localization::text("kusto_studio.cost.fabric.same_money_card"),
                    same_money
                        .unwrap_or_else(|| localization::text("kusto_studio.cost.fabric.no_match")),
                    None,
                    None,
                )),
        )
        .child(grid)
        .child(dim(localization::format(
            "kusto_studio.cost.fabric.assumes",
            &[
                ("stored", gigabytes(Some(stored_gb))),
                ("hot", gigabytes(Some(hot_gb))),
                ("hours", localization::decimal(inputs.hours.to_display(), 0)),
            ],
        )))
        .into_any_element()
    }

    // ---- free cluster ------------------------------------------------------

    fn free_page(&mut self, _: &mut Context<Self>) -> AnyElement {
        let limits = FREE_LIMITS;
        let original = self.sum_databases(|d| d.original);
        let databases = self
            .databases
            .ready()
            .filter(|(_, truncated)| !truncated)
            .map(|(all, _)| all.len() as u64);
        let schema = self.schema.ready().copied().flatten();
        let views = self
            .views
            .ready()
            .copied()
            .flatten()
            .and_then(|n| u64::try_from(n).ok());
        let size_row = |label: String, used: Option<Decimal>, limit: u64| {
            let over = used.is_some_and(|u| u > Decimal::whole(limit));
            (
                label,
                gigabytes(used),
                gigabytes(Some(Decimal::whole(limit))),
                over,
            )
        };
        let count_row = |label: String, used: Option<u64>, limit: u64| {
            let over = used.is_some_and(|u| u > limit);
            (
                label,
                count_or_unknown(used),
                localization::count(limit),
                over,
            )
        };
        let rows = [
            size_row(
                localization::text("kusto_studio.cost.free.original_item"),
                original,
                limits.original_gb,
            ),
            size_row(
                localization::text("kusto_studio.cost.free.stored_item"),
                self.cluster_stored_gb(),
                limits.stored_gb,
            ),
            count_row(
                localization::text("kusto_studio.cost.free.databases_item"),
                databases,
                limits.databases,
            ),
            count_row(
                localization::text("kusto_studio.cost.free.tables_item"),
                schema.map(|s| s.0),
                limits.tables_per_database,
            ),
            count_row(
                localization::text("kusto_studio.cost.free.columns_item"),
                schema.map(|s| s.1),
                limits.columns_per_table,
            ),
            count_row(
                localization::text("kusto_studio.cost.free.views_item"),
                views,
                limits.materialized_views_per_database,
            ),
        ];
        let mut cards = kit::card_row();
        for (label, used, limit, over) in rows {
            cards = cards.child(kit::card(
                label,
                used,
                Some(localization::format(
                    "kusto_studio.cost.free.limit_note",
                    &[("limit", limit)],
                )),
                over.then(Theme::error),
            ));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .child(dim(localization::format(
                "kusto_studio.cost.free.explain",
                &[("database_name", self.ctx.database())],
            )))
            .child(cards)
            .children(
                [
                    load_error(&self.databases),
                    load_error(&self.schema),
                    load_error(&self.views),
                ]
                .into_iter()
                .flatten(),
            )
            .into_any_element()
    }

    // ---- Log Analytics -----------------------------------------------------

    fn logs_page(&mut self, prices: &PriceSource, cx: &mut Context<Self>) -> AnyElement {
        let page = Self::column()
            .child(dim(localization::text("kusto_studio.cost.logs.explain")))
            .child(
                form()
                    .child(self.input(
                        localization::text("kusto_studio.cost.logs.gb_label"),
                        Field::LogGbPerDay,
                        cx,
                    ))
                    .child(kit::beside_boxes(
                        Button::new("kusto-cost-log-query")
                            .small()
                            .label(localization::text("kusto_studio.cost.logs.query_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let title =
                                    localization::text("kusto_studio.cost.logs.query_title");
                                this.ctx.open_kql(title, cost::ingestion_query(), cx);
                            })),
                    )),
            );
        let (Some(book), Some(gb)) = (prices.book.as_ref(), self.number(Field::LogGbPerDay, cx))
        else {
            return page
                .child(warn(localization::text(
                    "kusto_studio.cost.logs.needs_prices",
                )))
                .into_any_element();
        };
        let currency = self.currency(cx);
        let columns = vec![
            text_column(localization::text("kusto_studio.cost.logs.tier_column")),
            number_column(localization::format(
                "kusto_studio.cost.logs.month_column",
                &[("currency", currency.as_str())],
            )),
            number_column(localization::text("kusto_studio.cost.logs.from_column")),
        ];
        let choices = cost::commitment_choices(gb, book);
        let cheapest = choices.iter().filter_map(|c| c.month).min();
        let name = |tier: Option<u64>| match tier {
            Some(size) => localization::format(
                "kusto_studio.cost.logs.tier_name",
                &[("size", localization::count(size))],
            ),
            None => localization::text("kusto_studio.cost.logs.pay_as_you_go"),
        };
        // Only the cheapest of a full comparison is called the cheapest.
        let best = (choices.len() > 1 && choices.iter().all(|c| c.month.is_some()))
            .then(|| choices.iter().find(|c| c.month == cheapest))
            .flatten()
            .map(|c| name(c.gb_per_day));
        let scan = match book.logs_scan() {
            Some(price) => format!(
                "{} {currency}",
                localization::decimal(price.to_display(), price.places().min(6))
            ),
            None => localization::text("kusto_studio.cost.logs.unknown_scan"),
        };
        let rows = choices
            .iter()
            .map(|c| {
                vec![
                    CellValue::String(name(c.gb_per_day)),
                    cell(c.month),
                    match c.gb_per_day {
                        Some(_) => cell(c.worth_it_from),
                        None => CellValue::Null,
                    },
                ]
            })
            .collect();
        let grid = self.grid("logs", rows_table(columns, rows), cx);
        page.child(
            kit::card_row()
                .child(kit::card(
                    localization::text("kusto_studio.cost.logs.best_card"),
                    best.unwrap_or_else(|| {
                        localization::text("kusto_studio.cost.logs.unknown_best")
                    }),
                    None,
                    None,
                ))
                .child(kit::card(
                    localization::text("kusto_studio.cost.logs.scan_card"),
                    scan,
                    None,
                    None,
                )),
        )
        .child(grid)
        .child(dim(localization::text("kusto_studio.cost.logs.assumes")))
        .into_any_element()
    }

    // ---- cost exports ------------------------------------------------------

    fn exports_page(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let table = self.text(Field::ExportTable, cx);
        let mut buttons = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(Theme::scaled(8.0)));
        for (i, query) in CostExportQuery::ALL.into_iter().enumerate() {
            let label = localization::text(match query {
                CostExportQuery::ByService => "kusto_studio.cost.exports.by_service",
                CostExportQuery::DataExplorer => "kusto_studio.cost.exports.data_explorer",
                CostExportQuery::LogAnalytics => "kusto_studio.cost.exports.log_analytics",
                CostExportQuery::Increases => "kusto_studio.cost.exports.increases",
                CostExportQuery::UnusedCommitments => "kusto_studio.cost.exports.unused",
                CostExportQuery::ByTag => "kusto_studio.cost.exports.by_tag",
                CostExportQuery::UnusualDays => "kusto_studio.cost.exports.unusual_days",
            });
            let title = label.clone();
            buttons = buttons.child(
                Button::new(("kusto-cost-export", i))
                    .small()
                    .disabled(table.is_empty())
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let text = cost::cost_export_query(
                            query,
                            &this.text(Field::ExportTable, cx),
                            &this.text(Field::ExportTag, cx),
                        );
                        this.ctx.open_kql(title.clone(), text, cx);
                    })),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(12.0)))
            .child(dim(localization::text("kusto_studio.cost.exports.explain")))
            .child(
                form()
                    .child(self.input(
                        localization::text("kusto_studio.cost.exports.table_label"),
                        Field::ExportTable,
                        cx,
                    ))
                    .child(self.input(
                        localization::text("kusto_studio.cost.exports.tag_label"),
                        Field::ExportTag,
                        cx,
                    )),
            )
            .child(buttons)
            .into_any_element()
    }
}

fn load_error<T>(load: &Load<T>) -> Option<AnyElement> {
    match load {
        Load::Error(error) => Some(kit::error_block(error)),
        _ => None,
    }
}

fn load_state<T>(load: &Load<T>) -> AnyElement {
    load_error(load).unwrap_or_else(kit::loading)
}

/// A script to read and copy. SQLLY does not run it.
fn script(id: &'static str, title: String, text: String) -> AnyElement {
    let s = Theme::scaled;
    let copied = text.clone();
    div()
        .flex()
        .flex_col()
        .gap(px(s(4.0)))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(s(8.0)))
                .child(title)
                .child(
                    Button::new(id)
                        .xsmall()
                        .outline()
                        .label(localization::text("kusto_studio.cost.savings.copy_button"))
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(copied.clone()));
                        }),
                ),
        )
        .child(
            div()
                .p(px(s(8.0)))
                .rounded(px(s(5.0)))
                .border_1()
                .border_color(Theme::border())
                .font_family(Theme::editor_font_family())
                .text_size(px(Theme::font_size_ratio(0.9)))
                // One element a line: the text shaper refuses a newline.
                .children(text.lines().map(|line| {
                    div().child(if line.is_empty() {
                        " ".to_string()
                    } else {
                        line.to_string()
                    })
                })),
        )
        .into_any_element()
}
