//! Calculators for usage before it happens, Microsoft's SKU estimator, and
//! changes that move the bill.

use gpui_component::checkbox::Checkbox;
use sqlly_fabric::capacity::advisory::{DOCUMENTED, RELEASE_NOTES_URL};
use sqlly_fabric::capacity::estimate::{
    EstimatorInputs, copilot_cu_seconds, copy_cu_seconds, day_share_pct, mirror_headroom,
    orchestration_cu_seconds,
};
use sqlly_fabric::capacity::{cost, facts};

use super::*;

/// Share of a day's capacity from which an estimate is called out.
const LARGE_SHARE_PCT: f64 = 10.0;

fn documented_text(id: &str) -> String {
    t(match id {
        "onelake_spark" => "fabric_studio.capacity.change_onelake_spark",
        "onelake_names" => "fabric_studio.capacity.change_onelake_names",
        _ => "fabric_studio.capacity.change_ai_split",
    })
}

/// Said while no price change is known. Only a read that was compared with
/// an earlier one can say that nothing changed.
fn no_changes_text(entry: Option<&RegionPrice>) -> &'static str {
    if entry.is_some_and(|e| e.compared && e.error.is_none()) {
        "fabric_studio.capacity.no_price_changes"
    } else {
        "fabric_studio.capacity.prices_not_compared"
    }
}

impl FabricStudioView {
    pub(super) fn render_calculators(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(self.render_copilot(cx))
            .child(self.render_mirroring_calculator(cx))
            .child(self.render_data_movement(cx))
            .child(self.render_estimator(cx))
            .into_any_element()
    }

    /// An estimate as CU seconds, share of the day and list value.
    fn estimate_lines(&self, card: Div, cu_seconds: f64, cx: &App) -> Div {
        let capacity = self.panels.capacity.capacity();
        let share = capacity
            .and_then(|c| sku::f_sku_units(&c.sku))
            .and_then(|u| day_share_pct(cu_seconds, u));
        let price = capacity.and_then(|c| self.cu_price(c, cx));
        card.child(line(tf(
            "fabric_studio.capacity.estimate_cu",
            &[("cu", format!("{cu_seconds:.0}").as_str())],
        )))
        .when_some(share, |d, share| {
            let text = tf(
                "fabric_studio.capacity.estimate_share",
                &[("percent", format!("{share:.2}%").as_str())],
            );
            d.child(if share >= LARGE_SHARE_PCT {
                warning(text)
            } else {
                line(text)
            })
        })
        .when_some(price, |d, p| {
            d.child(line(tf(
                "fabric_studio.capacity.estimate_value",
                &[(
                    "amount",
                    format_amount(p.amount_for_cu_seconds(cu_seconds), &p.currency).as_str(),
                )],
            )))
            .child(note(self.price_basis(&p)))
        })
    }

    fn render_copilot(&self, cx: &mut Context<Self>) -> Div {
        let f = &self.panels.capacity.fields;
        let card = block("fabric_studio.capacity.copilot_title")
            .child(note(t("fabric_studio.capacity.copilot_help")))
            .child(
                row()
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.input_tokens",
                        &f.copilot_input,
                        140.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.cached_tokens",
                        &f.copilot_cached,
                        140.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.output_tokens",
                        &f.copilot_output,
                        140.0,
                    ))
                    .child(source_button(
                        "fabric-capacity-copilot-source",
                        facts::COPILOT_URL,
                    )),
            );
        match (typed(&f.copilot_input, cx), typed(&f.copilot_output, cx)) {
            (Some(input), Some(output)) => {
                let cached = typed(&f.copilot_cached, cx).unwrap_or(0.0);
                self.estimate_lines(card, copilot_cu_seconds(input, cached, output), cx)
            }
            _ => card,
        }
    }

    fn render_mirroring_calculator(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let card = block("fabric_studio.capacity.mirroring_title")
            .child(note(t("fabric_studio.capacity.mirroring_help")))
            .child(
                row()
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.mirrored_gb",
                        &state.fields.mirrored_gb,
                        160.0,
                    ))
                    .child(source_button(
                        "fabric-capacity-mirroring-source",
                        facts::MIRRORING_URL,
                    )),
            );
        let Some(capacity) = state.capacity() else {
            return card;
        };
        let (Some(units), Some(used)) = (
            sku::f_sku_units(&capacity.sku),
            typed(&state.fields.mirrored_gb, cx),
        ) else {
            return card;
        };
        let prices = self.region_prices(capacity);
        let h = mirror_headroom(
            units,
            is_paused(capacity),
            used,
            prices.and_then(RetailPrices::mirror_storage),
        );
        let tb = |v: f64| format!("{v:.2}");
        let card = card.child(line(match h.used_pct {
            Some(p) => tf(
                "fabric_studio.capacity.mirroring_used",
                &[
                    ("used", tb(h.used_tb).as_str()),
                    ("free", tb(h.free_tb).as_str()),
                    ("percent", pct(p).as_str()),
                ],
            ),
            None => t("fabric_studio.capacity.mirroring_no_allowance"),
        }));
        if h.over_tb <= 0.0 {
            return card;
        }
        card.child(warning(match (h.monthly_charge, prices) {
            (Some(amount), Some(p)) => tf(
                "fabric_studio.capacity.mirroring_over",
                &[
                    ("over", tb(h.over_tb).as_str()),
                    ("amount", format_amount(amount, &p.currency).as_str()),
                ],
            ),
            _ => tf(
                "fabric_studio.capacity.mirroring_over_unpriced",
                &[("over", tb(h.over_tb).as_str())],
            ),
        }))
    }

    fn render_data_movement(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let f = &state.fields;
        let this = cx.entity();
        let card = block("fabric_studio.capacity.movement_title")
            .child(note(t("fabric_studio.capacity.movement_help")))
            .child(
                row()
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.copy_hours",
                        &f.copy_hours,
                        120.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.copy_throughput",
                        &f.copy_throughput,
                        160.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.activity_runs",
                        &f.activity_runs,
                        160.0,
                    ))
                    .child(
                        Checkbox::new("fabric-capacity-incremental")
                            .checked(state.incremental)
                            .label(t("fabric_studio.capacity.incremental"))
                            .on_click(move |on: &bool, _w, app| {
                                this.update(app, |this, cx| {
                                    this.panels.capacity.incremental = *on;
                                    cx.notify();
                                })
                            }),
                    )
                    .child(source_button(
                        "fabric-capacity-movement-source",
                        if state.incremental {
                            facts::COPY_JOB_URL
                        } else {
                            facts::PIPELINE_URL
                        },
                    )),
            );
        let (Some(hours), Some(throughput)) =
            (typed(&f.copy_hours, cx), typed(&f.copy_throughput, cx))
        else {
            return card;
        };
        let runs = typed(&f.activity_runs, cx).unwrap_or(0.0);
        let cu =
            copy_cu_seconds(hours, throughput, state.incremental) + orchestration_cu_seconds(runs);
        self.estimate_lines(card, cu, cx)
    }

    /// What the estimator asks for, filled in from this tenant where known.
    fn estimator_inputs(&self, cx: &App) -> EstimatorInputs {
        let f = &self.panels.capacity.fields;
        let mut workloads: Vec<String> = self
            .state
            .inventory
            .ready()
            .into_iter()
            .flat_map(|inv| &inv.items)
            .map(|i| item_type_label(&i.item_type))
            .collect();
        workloads.sort();
        workloads.dedup();
        EstimatorInputs {
            data_gb: typed(&f.data_gb, cx),
            tables: typed(&f.tables, cx).map(|n| n as usize),
            batches_per_day: typed(&f.batches, cx),
            workloads,
        }
    }

    fn render_estimator(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let f = &state.fields;
        let price = state.capacity().and_then(|c| self.cu_price(c, cx));
        let recommended = typed_text(&f.recommended, cx).map(|name| {
            match (sku::f_sku_units(&name).filter(|u| *u > 0), &price) {
                (Some(units), Some(p)) => tf(
                    "fabric_studio.capacity.monthly_cost",
                    &[
                        (
                            "amount",
                            format_amount(cost::monthly(p, units), &p.currency).as_str(),
                        ),
                        ("units", units.to_string().as_str()),
                    ],
                ),
                (Some(_), None) => t("fabric_studio.capacity.needs_price"),
                (None, _) => t("fabric_studio.capacity.not_f_sku"),
            }
        });
        let from_use = self.capacity_health().map(|h| {
            let units = h.latest.units * h.average_pct / 100.0;
            let sku = sku::smallest_f_sku(units).map_or_else(|| "?".into(), |u| format!("F{u}"));
            tf(
                "fabric_studio.capacity.size_from_use",
                &[
                    ("units", format!("{units:.1}").as_str()),
                    ("sku", sku.as_str()),
                    ("peak", pct(h.peak_pct).as_str()),
                ],
            )
        });
        block("fabric_studio.capacity.estimator_title")
            .child(note(t("fabric_studio.capacity.estimator_help")))
            .child(
                row()
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.data_gb",
                        &f.data_gb,
                        140.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.tables",
                        &f.tables,
                        120.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.batches",
                        &f.batches,
                        140.0,
                    ))
                    .child(
                        Button::new("fabric-capacity-estimator-copy")
                            .small()
                            .outline()
                            .label(t("fabric_studio.capacity.copy_answers"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this.estimator_inputs(cx).to_text();
                                this.copy(text, "fabric_studio.notices.copied", cx);
                            })),
                    )
                    .child(
                        Button::new("fabric-capacity-estimator-open")
                            .small()
                            .outline()
                            .label(t("fabric_studio.capacity.open_estimator"))
                            .tooltip(facts::ESTIMATOR_URL)
                            .on_click(|_, _, _| {
                                // The address is in the tooltip when no
                                // browser opens.
                                let _ = crate::browser_open::open_in_browser(facts::ESTIMATOR_URL);
                            }),
                    ),
            )
            .child(row().child(Self::capacity_field(
                "fabric_studio.capacity.recommended",
                &f.recommended,
                140.0,
            )))
            .when_some(recommended, |d, text| d.child(line(text)))
            .when_some(from_use, |d, text| {
                d.child(line(text)).when(!state.windows_complete, |d| {
                    d.child(warning(t("fabric_studio.capacity.events_cut_off")))
                })
            })
    }

    // ---- changes --------------------------------------------------------------

    pub(super) fn render_billing_changes(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.panels.capacity;
        let region = state.capacity().map(|c| sku::arm_region(&c.region));
        let entry = region.as_ref().and_then(|r| state.prices.get(r));
        let currency = entry
            .and_then(|e| e.prices.as_ref())
            .map(|p| p.currency.clone())
            .unwrap_or_default();
        let rows: Vec<Vec<String>> = entry
            .into_iter()
            .flat_map(|e| &e.changes)
            .map(|c| {
                let price =
                    |p: Option<f64>| p.map(|p| format!("{p} {currency}")).unwrap_or_default();
                vec![
                    c.meter.clone(),
                    price(c.before),
                    price(c.after),
                    c.effective
                        .map(|d| d.date_naive().to_string())
                        .unwrap_or_default(),
                ]
            })
            .collect();
        let mut prices = block("fabric_studio.capacity.price_changes_title");
        prices = if rows.is_empty() {
            prices.child(note(t(no_changes_text(entry))))
        } else {
            prices.child(self.capacity_grid(
                "changes",
                &[
                    "fabric_studio.capacity.col_meter",
                    "fabric_studio.capacity.col_before",
                    "fabric_studio.capacity.col_after",
                    "fabric_studio.capacity.col_from",
                ],
                rows,
                cx,
            ))
        };
        let documented = block("fabric_studio.capacity.documented_title")
            .child(note(tf(
                "fabric_studio.capacity.documented_help",
                &[("date", facts::READ_ON)],
            )))
            .children(DOCUMENTED.iter().map(|d| {
                let text = format!("{}: {}", d.from, documented_text(d.id));
                row()
                    .child(if d.can_cost_more {
                        warning(text).px(px(0.0))
                    } else {
                        line(text).px(px(0.0))
                    })
                    .child(source_button(d.id, d.url))
            }))
            .child(row().child(source_button(
                "fabric-capacity-release-notes",
                RELEASE_NOTES_URL,
            )));
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(prices)
            .child(documented)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_price_change_is_claimed_only_after_a_comparison() {
        const NONE: &str = "fabric_studio.capacity.no_price_changes";
        assert_ne!(no_changes_text(None), NONE);
        let mut entry = RegionPrice::default();
        assert_ne!(no_changes_text(Some(&entry)), NONE);
        entry.compared = true;
        assert_eq!(no_changes_text(Some(&entry)), NONE);
        entry.error = Some(PriceError::Failed("offline".into()));
        assert_ne!(no_changes_text(Some(&entry)), NONE);
    }
}
