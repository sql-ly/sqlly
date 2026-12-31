//! Chargeback by use, and ways to pay less.

use sqlly_fabric::capacity::chargeback::{Chargeback, to_csv};
use sqlly_fabric::capacity::{cost, facts, on_demand};
use sqlly_fabric::capacity_metrics::HOURS_PER_MONTH;

use super::*;

/// Whether usage read for `read_for` says anything about `selected`. Usage
/// read for no capacity in particular can hold any.
fn usage_covers(read_for: Option<&str>, selected: &str) -> bool {
    read_for.is_none_or(|id| id.eq_ignore_ascii_case(selected))
}

impl FabricStudioView {
    /// What the shares divide: the amount the user typed, else a month at
    /// the capacity's price. The flag says which.
    fn paid_amount(&self, cx: &App) -> Option<(f64, String, bool)> {
        let state = &self.panels.capacity;
        if let Some(paid) = typed(&state.fields.paid, cx) {
            return Some((paid, self.currency(cx), true));
        }
        let capacity = state.capacity()?;
        let units = sku::f_sku_units(&capacity.sku).filter(|u| *u > 0)?;
        let price = self.cu_price(capacity, cx)?;
        Some((cost::monthly(&price, units), price.currency, false))
    }

    /// The selected capacity's usage. A pasted report may name capacities
    /// by name or not at all.
    pub(super) fn selected_usage(&self) -> Vec<chargeback::Usage> {
        let state = &self.panels.capacity;
        let (Some(parsed), Some(selected)) = (&state.usage, state.capacity()) else {
            return Vec::new();
        };
        parsed
            .usage
            .iter()
            .filter(|u| {
                if u.capacity_id.is_empty() {
                    u.capacity_name.is_empty()
                        || u.capacity_name.eq_ignore_ascii_case(&selected.display_name)
                } else {
                    u.capacity_id.eq_ignore_ascii_case(&selected.id)
                }
            })
            .cloned()
            .collect()
    }

    /// That usage divided by the current grouping. `None` while no usage of
    /// the selected capacity has been read.
    fn current_chargeback(&self, cx: &App) -> Option<(Chargeback, String)> {
        let state = &self.panels.capacity;
        state.usage.as_ref()?;
        let selected = state.capacity()?;
        if !usage_covers(state.usage_capacity.as_deref(), &selected.id) {
            return None;
        }
        let mine = self.selected_usage();
        let paid = self.paid_amount(cx);
        let currency = paid
            .as_ref()
            .map_or_else(|| self.currency(cx), |(_, c, _)| c.clone());
        Some((
            chargeback::chargeback(&mine, state.group, paid.map(|(p, _, _)| p)),
            currency,
        ))
    }

    pub(super) fn render_chargeback(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let source = self.render_usage_source(cx);
        let report = self.current_chargeback(cx);
        let shares = match report {
            Some((report, currency)) => self.render_shares(&report, &currency, cx),
            None => block("fabric_studio.capacity.shares_title")
                .child(note(t("fabric_studio.capacity.usage_not_read"))),
        };
        let caps = self.render_workspace_caps(cx);
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(shares)
            .child(caps)
            .child(source)
            .into_any_element()
    }

    fn render_shares(
        &mut self,
        report: &Chargeback,
        currency: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        let paid = self.paid_amount(cx);
        let state = &self.panels.capacity;
        let units = state.capacity().and_then(|c| sku::f_sku_units(&c.sku));
        let complete = state.usage_complete;
        let skipped = state.usage.as_ref().map_or(0, |u| u.skipped);
        let restated: Vec<String> = state
            .restated
            .iter()
            .map(|r| {
                tf(
                    "fabric_studio.capacity.restated_line",
                    &[
                        ("date", r.date.to_string().as_str()),
                        ("before", cu_hours(r.before_cu_hours).as_str()),
                        ("after", cu_hours(r.after_cu_hours).as_str()),
                    ],
                )
            })
            .collect();
        let this = cx.entity();
        let controls = row()
            .child(segmented_control(
                "fabric-capacity-group",
                [
                    (GroupBy::Workspace, t("fabric_studio.capacity.by_workspace")),
                    (GroupBy::Domain, t("fabric_studio.capacity.by_domain")),
                    (GroupBy::Item, t("fabric_studio.capacity.by_item")),
                ],
                state.group,
                move |v, _w, app| {
                    this.update(app, |this, cx| {
                        this.panels.capacity.group = v;
                        cx.notify();
                    })
                },
            ))
            .child(Self::capacity_field(
                "fabric_studio.capacity.paid",
                &state.fields.paid,
                160.0,
            ))
            .child(
                Button::new("fabric-capacity-copy-shares")
                    .small()
                    .outline()
                    .disabled(report.shares.is_empty())
                    .label(t("fabric_studio.capacity.copy_csv"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some((report, currency)) = this.current_chargeback(cx) {
                            this.copy(
                                to_csv(&report, &currency),
                                "fabric_studio.notices.copied",
                                cx,
                            );
                        }
                    })),
            );
        let basis = match paid {
            Some((amount, currency, typed)) => tf(
                if typed {
                    "fabric_studio.capacity.shares_of_paid"
                } else {
                    "fabric_studio.capacity.shares_of_month"
                },
                &[("amount", format_amount(amount, &currency).as_str())],
            ),
            None => t("fabric_studio.capacity.shares_unpriced"),
        };
        let mut card = block("fabric_studio.capacity.shares_title")
            .child(controls)
            .child(line(basis))
            .child(note(t("fabric_studio.capacity.share_note")));
        if report.shares.is_empty() {
            return card.child(note(t("fabric_studio.capacity.no_usage")));
        }
        let rows = report
            .shares
            .iter()
            .map(|x| {
                vec![
                    if x.name.is_empty() {
                        t("fabric_studio.capacity.unnamed")
                    } else {
                        x.name.clone()
                    },
                    x.detail.clone(),
                    cu_hours(x.cu_hours),
                    pct(x.share_pct),
                    x.amount
                        .map(|a| format_amount(a, currency))
                        .unwrap_or_default(),
                ]
            })
            .collect();
        card = card.child(self.capacity_grid(
            "shares",
            &[
                "fabric_studio.capacity.col_name",
                "fabric_studio.capacity.col_detail",
                "fabric_studio.capacity.col_cu_hours",
                "fabric_studio.capacity.col_share",
                "fabric_studio.capacity.col_share_amount",
            ],
            rows,
            cx,
        ));
        if let Some(used) = units.and_then(|u| report.used_pct(u)) {
            card = card.child(line(tf(
                "fabric_studio.capacity.used_of_capacity",
                &[
                    ("percent", pct(used).as_str()),
                    ("days", report.days.to_string().as_str()),
                ],
            )));
        }
        card.when(report.on_demand_cu_hours > 0.0, |d| {
            d.child(note(tf(
                "fabric_studio.capacity.on_demand_apart",
                &[("hours", cu_hours(report.on_demand_cu_hours).as_str())],
            )))
        })
        .when(report.unbilled_cu_hours > 0.0, |d| {
            d.child(note(tf(
                "fabric_studio.capacity.unbilled_apart",
                &[("hours", cu_hours(report.unbilled_cu_hours).as_str())],
            )))
        })
        .when(report.unknown_mode_cu_hours > 0.0, |d| {
            d.child(note(tf(
                "fabric_studio.capacity.unknown_mode",
                &[("hours", cu_hours(report.unknown_mode_cu_hours).as_str())],
            )))
        })
        .when(skipped > 0, |d| {
            d.child(warning(tf(
                "fabric_studio.capacity.rows_skipped",
                &[("count", skipped.to_string().as_str())],
            )))
        })
        .when(!complete, |d| {
            d.child(warning(t("fabric_studio.capacity.usage_cut_off")))
        })
        .when(!restated.is_empty(), |d| {
            d.child(warning(t("fabric_studio.capacity.restated_title")))
                .children(restated.into_iter().map(note))
        })
    }

    fn render_usage_source(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let ready = self.capacity_kql(Read::Usage, cx).is_some() && state.source.is_some();
        let reading = state.reading(Read::Usage);
        let error = state.read_error(Read::Usage).map(str::to_string);
        let paste = Button::new("fabric-capacity-paste")
            .small()
            .outline()
            .label(t("fabric_studio.capacity.paste_usage"))
            .tooltip(t("fabric_studio.capacity.paste_usage_tooltip"))
            .on_click(cx.listener(|this, _, _, cx| this.paste_usage(cx)));
        block("fabric_studio.capacity.usage_title")
            .child(note(t("fabric_studio.capacity.usage_help")))
            .child(if self.is_live() {
                self.render_source_fields(
                    "fabric_studio.capacity.usage_table",
                    &state.fields.usage_table,
                )
                .child(
                    Button::new("fabric-capacity-read-usage")
                        .small()
                        .outline()
                        .disabled(!ready || reading)
                        .label(t(if reading {
                            "fabric_studio.capacity.reading"
                        } else {
                            "fabric_studio.capacity.read_usage"
                        }))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.run_capacity_kql(Read::Usage, cx)),
                        ),
                )
                .child(
                    Button::new("fabric-capacity-open-usage")
                        .small()
                        .ghost()
                        .disabled(!ready)
                        .label(t("fabric_studio.capacity.open_kql"))
                        .on_click(
                            cx.listener(|this, _, _, cx| this.open_capacity_kql(Read::Usage, cx)),
                        ),
                )
                .child(paste)
            } else {
                row().child(paste)
            })
            .when_some(error, |d, e| {
                d.child(warning(tf(
                    "fabric_studio.capacity.read_failed",
                    &[("error", e.as_str())],
                )))
            })
            .child(row().child(source_button(
                "fabric-capacity-usage-source",
                facts::OPERATION_EVENTS_URL,
            )))
    }

    // ---- savings --------------------------------------------------------------

    pub(super) fn render_savings(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let reservation = self.render_reservation(cx);
        let on_demand = self.render_on_demand(cx);
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(reservation)
            .child(on_demand)
            .into_any_element()
    }

    fn render_reservation(&mut self, cx: &mut Context<Self>) -> Div {
        let title = "fabric_studio.capacity.reservation_title";
        let state = &self.panels.capacity;
        let Some(capacity) = state.capacity() else {
            return block(title);
        };
        let units = sku::f_sku_units(&capacity.sku).filter(|u| *u > 0);
        let (Some(units), Some(price)) = (units, self.cu_price(capacity, cx)) else {
            return block(title).child(note(t("fabric_studio.capacity.needs_price")));
        };
        let terms = self.reservation_terms(capacity);
        // A reservation in another currency cannot be compared.
        let same_currency = self
            .region_prices(capacity)
            .is_none_or(|p| p.currency == price.currency);
        let hours = typed(&state.fields.reservation_hours, cx)
            .unwrap_or(HOURS_PER_MONTH)
            .min(HOURS_PER_MONTH);
        let field = Self::capacity_field(
            "fabric_studio.capacity.hours_per_month",
            &state.fields.reservation_hours,
            120.0,
        );
        let card = block(title).child(row().child(field).child(source_button(
            "fabric-capacity-reservation-source",
            facts::RESERVATION_URL,
        )));
        if terms.is_empty() || !same_currency {
            return card.child(note(t("fabric_studio.capacity.no_reservation_price")));
        }
        let options = cost::reservations(&price, &terms, units, hours);
        let money = |a: f64| format_amount(a, &price.currency);
        let best = options
            .iter()
            .filter(|o| o.saving_per_month > 0.0)
            .max_by(|a, b| a.saving_per_month.total_cmp(&b.saving_per_month));
        // Equal savings: the shorter commitment is the better deal.
        let best = best.map(|b| {
            options
                .iter()
                .find(|o| (o.saving_per_month - b.saving_per_month).abs() < 0.01)
                .unwrap_or(b)
        });
        let advice = match best {
            Some(o) => tf(
                "fabric_studio.capacity.reservation_saves",
                &[
                    ("years", o.years.to_string().as_str()),
                    ("amount", money(o.saving_per_month).as_str()),
                ],
            ),
            None => t("fabric_studio.capacity.reservation_costs_more"),
        };
        let rows = options
            .iter()
            .map(|o| {
                vec![
                    o.years.to_string(),
                    money(o.per_month),
                    money(o.saving_per_month),
                    money(o.commitment),
                    format!("{:.0}", o.break_even_hours),
                ]
            })
            .collect();
        let payg = tf(
            "fabric_studio.capacity.payg_month",
            &[
                (
                    "amount",
                    money(price.per_cu_hour * f64::from(units) * hours).as_str(),
                ),
                ("hours", format!("{hours:.0}").as_str()),
            ],
        );
        let basis = self.price_basis(&price);
        card.child(line(advice))
            .child(line(payg))
            .child(self.capacity_grid(
                "reservations",
                &[
                    "fabric_studio.capacity.col_years",
                    "fabric_studio.capacity.col_month",
                    "fabric_studio.capacity.col_saving",
                    "fabric_studio.capacity.col_commitment",
                    "fabric_studio.capacity.col_break_even_hours",
                ],
                rows,
                cx,
            ))
            .child(note(t("fabric_studio.capacity.reservation_note")))
            .child(note(basis))
    }

    fn render_on_demand(&mut self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let workload = &on_demand::WORKLOADS[state.workload];
        let card = block("fabric_studio.capacity.on_demand_title")
            .child(note(t("fabric_studio.capacity.on_demand_help")))
            .child(
                row()
                    .child(
                        div()
                            .w(s(280.0))
                            .child(Select::new(&state.workload_select).small()),
                    )
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.cu_hours_per_month",
                        &state.fields.on_demand_hours,
                        160.0,
                    ))
                    .child(source_button(
                        "fabric-capacity-on-demand-source",
                        facts::MULTIPLIERS_URL,
                    )),
            );
        let Some(capacity) = state.capacity() else {
            return card;
        };
        let Some(price) = self.cu_price(capacity, cx) else {
            return card.child(note(t("fabric_studio.capacity.needs_price")));
        };
        let rate = on_demand::rate(workload, &price, self.retail_for(capacity, cx));
        let rate_line = line(tf(
            if rate.from_azure {
                "fabric_studio.capacity.on_demand_rate_azure"
            } else {
                "fabric_studio.capacity.on_demand_rate_own"
            },
            &[
                (
                    "price",
                    format_amount(rate.per_cu_hour, &price.currency).as_str(),
                ),
                ("multiplier", workload.multiplier.value.to_string().as_str()),
            ],
        ));
        let card = card.child(rate_line);
        let Some(c) = typed(&state.fields.on_demand_hours, cx)
            .and_then(|hours| on_demand::compare(&price, &[(hours, rate)]))
        else {
            return card;
        };
        let money = |a: f64| format_amount(a, &price.currency);
        let verdict = match (c.smallest_that_fits, c.provisioned_is_cheaper()) {
            (Some(units), Some(cheaper)) => tf(
                if cheaper {
                    "fabric_studio.capacity.provisioned_cheaper"
                } else {
                    "fabric_studio.capacity.on_demand_cheaper"
                },
                &[
                    ("amount", money(c.on_demand_monthly).as_str()),
                    ("sku", format!("F{units}").as_str()),
                    ("sku_amount", money(cost::monthly(&price, units)).as_str()),
                ],
            ),
            _ => t("fabric_studio.capacity.too_large"),
        };
        let rows = c
            .skus
            .iter()
            .map(|k| {
                vec![
                    format!("F{}", k.units),
                    money(k.monthly),
                    cu_hours(k.break_even_cu_hours),
                    pct(k.break_even_pct),
                ]
            })
            .collect();
        let basis = self.price_basis(&price);
        card.child(line(verdict))
            .child(self.capacity_grid(
                "on_demand",
                &[
                    "fabric_studio.capacity.col_sku",
                    "fabric_studio.capacity.col_month",
                    "fabric_studio.capacity.col_break_even_cu",
                    "fabric_studio.capacity.col_break_even_pct",
                ],
                rows,
                cx,
            ))
            .child(note(t("fabric_studio.capacity.on_demand_note")))
            .child(note(basis))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_read_for_one_capacity_says_nothing_about_another() {
        assert!(usage_covers(Some("CAP-A"), "cap-a"));
        assert!(!usage_covers(Some("cap-a"), "cap-b"));
        assert!(usage_covers(None, "cap-b"));
    }
}
