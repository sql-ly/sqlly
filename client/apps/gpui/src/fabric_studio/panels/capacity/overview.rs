//! The capacity list, the throttling banner, limits and the event source.

use gpui_component::checkbox::Checkbox;
use sqlly_fabric::capacity::arm::PowerAction;
use sqlly_fabric::capacity::health::{Health, Stage, summarize, trend};
use sqlly_fabric::capacity::overage::workspace_cap;
use sqlly_fabric::capacity::{cost, facts};

use super::*;

/// Bars of the utilization chart.
const TREND_BARS: usize = 120;

/// Whether the stage's text needs the note that overage may bill the use that
/// would otherwise be slowed down or refused.
fn overage_applies(
    stage: Stage,
    capacity_id: &str,
    overage: &HashMap<String, Load<OverageConfig>>,
) -> bool {
    stage != Stage::Normal
        && overage.iter().any(|(id, o)| {
            id.eq_ignore_ascii_case(capacity_id) && o.ready().is_some_and(|o| o.enabled)
        })
}

fn stage_text(stage: Stage) -> (String, String) {
    let (title, body) = match stage {
        Stage::Normal => (
            "fabric_studio.capacity.stage_normal",
            "fabric_studio.capacity.stage_normal_body",
        ),
        Stage::InteractiveDelay => (
            "fabric_studio.capacity.stage_delay",
            "fabric_studio.capacity.stage_delay_body",
        ),
        Stage::InteractiveRejection => (
            "fabric_studio.capacity.stage_interactive",
            "fabric_studio.capacity.stage_interactive_body",
        ),
        Stage::BackgroundRejection => (
            "fabric_studio.capacity.stage_background",
            "fabric_studio.capacity.stage_background_body",
        ),
    };
    (t(title), t(body))
}

fn level_color(pct: f64) -> Hsla {
    if pct > facts::THROTTLE_AT_PCT.value {
        Theme::error()
    } else if pct > 80.0 {
        Theme::warning()
    } else {
        Theme::success()
    }
}

/// A labelled bar that is full at the throttling limit. The figure is
/// written out, so the colour is never the only sign.
fn meter(label: String, value: f64) -> Div {
    div()
        .flex_1()
        .min_w(s(180.0))
        .flex()
        .flex_col()
        .gap(s(4.0))
        .child(
            div()
                .flex()
                .flex_row()
                .justify_between()
                .gap(s(8.0))
                .child(div().text_color(Theme::text_dim()).child(label))
                .child(div().text_color(Theme::text()).child(pct(value))),
        )
        .child(
            div()
                .h(s(6.0))
                .w_full()
                .rounded(s(3.0))
                .overflow_hidden()
                .bg(Theme::border())
                .child(
                    div()
                        .h_full()
                        .w(relative((value / 100.0).clamp(0.0, 1.0) as f32))
                        .bg(level_color(value)),
                ),
        )
}

impl FabricStudioView {
    /// The selected capacity's health, from the events read last.
    pub(super) fn capacity_health(&self) -> Option<Health> {
        let state = &self.panels.capacity;
        let id = state.selected.as_ref()?;
        let mine: Vec<_> = state
            .windows
            .as_ref()?
            .windows
            .iter()
            .filter(|w| w.capacity_id.eq_ignore_ascii_case(id))
            .cloned()
            .collect();
        summarize(&mine, &state.states).into_iter().next()
    }

    pub(super) fn render_capacity_overview(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let grid = self.render_capacity_list(cx);
        div()
            .w_full()
            .flex()
            .flex_col()
            .child(self.render_capacity_banner())
            .child(self.render_selected_capacity(cx))
            .child(grid)
            .child(self.render_price_settings(cx))
            .child(self.render_event_source(cx))
            .into_any_element()
    }

    fn render_capacity_banner(&self) -> Div {
        let state = &self.panels.capacity;
        let title = "fabric_studio.capacity.health_title";
        let Some(h) = self.capacity_health() else {
            let read = state.windows.is_some();
            return block(title)
                .child(note(t(if read {
                    "fabric_studio.capacity.health_no_events"
                } else {
                    "fabric_studio.capacity.health_not_read"
                })))
                .when(!state.windows_complete, |d| {
                    d.child(warning(t("fabric_studio.capacity.events_cut_off")))
                });
        };
        let now = Utc::now();
        if h.is_paused() {
            return block(title).child(line(t("fabric_studio.capacity.health_paused")));
        }
        let (stage, body) = stage_text(h.stage);
        let color = match h.stage {
            Stage::Normal => Theme::success(),
            Stage::InteractiveDelay => Theme::warning(),
            _ => Theme::error(),
        };
        let bars = trend(
            state
                .windows
                .as_ref()
                .map(|w| w.windows.as_slice())
                .unwrap_or_default(),
            &h.latest.capacity_id,
            TREND_BARS,
        );
        block(title)
            .child(
                div()
                    .px(s(16.0))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(8.0))
                    .child(icon(AppIcon::Info, color))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(stage),
                    ),
            )
            .child(line(body))
            .when(
                overage_applies(h.stage, &h.latest.capacity_id, &state.overage),
                |d| d.child(note(t("fabric_studio.capacity.stage_overage_note"))),
            )
            .when(h.is_stale(now), |d| {
                d.child(warning(tf(
                    "fabric_studio.capacity.health_stale",
                    &[("time", utc(h.latest.start).as_str())],
                )))
            })
            .when(
                h.state
                    .as_ref()
                    .is_some_and(StateChange::surge_protection_active),
                |d| d.child(warning(t("fabric_studio.capacity.surge_active"))),
            )
            .child(
                row()
                    .child(meter(
                        t("fabric_studio.capacity.next_10_minutes"),
                        h.latest.delay_pct,
                    ))
                    .child(meter(
                        t("fabric_studio.capacity.next_60_minutes"),
                        h.latest.interactive_rejection_pct,
                    ))
                    .child(meter(
                        t("fabric_studio.capacity.next_24_hours"),
                        h.latest.background_rejection_pct,
                    )),
            )
            .child(line(tf(
                "fabric_studio.capacity.utilization_line",
                &[
                    ("now", pct(h.latest.utilization_pct()).as_str()),
                    ("average", pct(h.average_pct).as_str()),
                    ("peak", pct(h.peak_pct).as_str()),
                    ("since", utc(h.first).as_str()),
                ],
            )))
            .child(
                div()
                    .mx(s(16.0))
                    .h(s(56.0))
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap(px(1.0))
                    .border_b_1()
                    .border_color(Theme::border())
                    .children(bars.into_iter().map(|(_, value)| {
                        // Twice the capacity fills the height.
                        div()
                            .flex_1()
                            .h(relative((value / 200.0).clamp(0.02, 1.0) as f32))
                            .bg(level_color(value))
                    })),
            )
            .child(note(tf(
                "fabric_studio.capacity.events_note",
                &[("time", utc(h.latest.start).as_str())],
            )))
            .when(!state.windows_complete, |d| {
                d.child(warning(t("fabric_studio.capacity.events_cut_off")))
            })
    }

    fn render_selected_capacity(&self, cx: &mut Context<Self>) -> Div {
        let Some(capacity) = self.panels.capacity.capacity() else {
            return div();
        };
        let units = sku::f_sku_units(&capacity.sku);
        let price = self.cu_price(capacity, cx);
        let paused = is_paused(capacity);
        let cost_line = match (units, &price) {
            (Some(0), _) => t("fabric_studio.capacity.f0_cost"),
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
            (Some(_), None) => t("fabric_studio.capacity.cost_unknown"),
            (None, _) => t("fabric_studio.capacity.not_f_sku"),
        };
        let mut card = block("fabric_studio.capacity.selected_title")
            .child(line(cost_line))
            .when_some(price.as_ref(), |d, p| d.child(note(self.price_basis(p))))
            .when(paused, |d| {
                d.child(note(t("fabric_studio.capacity.paused_note")))
            });
        card = match self.panels.capacity.overage.get(&capacity.id) {
            Some(Load::Ready(o)) if o.enabled => {
                let listed = self
                    .retail_for(capacity, cx)
                    .and_then(RetailPrices::overage_rate);
                let hours = o
                    .threshold_cu_hours
                    .map_or_else(|| "?".to_string(), cu_hours);
                let extra = price
                    .as_ref()
                    .and_then(|p| Some((o.daily_exposure(p, listed)?, &p.currency)));
                card.child(match extra {
                    Some((amount, currency)) => warning(tf(
                        "fabric_studio.capacity.overage_on",
                        &[
                            ("hours", hours.as_str()),
                            ("amount", format_amount(amount, currency).as_str()),
                        ],
                    )),
                    None => warning(tf(
                        "fabric_studio.capacity.overage_on_unpriced",
                        &[("hours", hours.as_str())],
                    )),
                })
            }
            Some(Load::Ready(_)) => card.child(note(t("fabric_studio.capacity.overage_off"))),
            Some(Load::Failed(f)) => card.child(note(tf(
                "fabric_studio.capacity.overage_failed",
                &[("error", failure_line(f).as_str())],
            ))),
            _ => card,
        };
        card.when(units.is_some_and(|u| u > 0), |d| {
            let (label, action) = if paused {
                ("fabric_studio.capacity.resume", PowerAction::Resume)
            } else {
                ("fabric_studio.capacity.pause", PowerAction::Pause)
            };
            d.child(
                row().child(
                    Button::new("fabric-capacity-power")
                        .small()
                        .outline()
                        .label(t(label))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.open_power_dialog(action, window, cx);
                        })),
                ),
            )
        })
    }

    fn render_capacity_list(&mut self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let complete = state.complete;
        let rows: Vec<Vec<String>> = state
            .capacities
            .ready()
            .into_iter()
            .flatten()
            .map(|c| {
                let units = sku::f_sku_units(&c.sku);
                let month = units
                    .filter(|u| *u > 0)
                    .zip(self.cu_price(c, cx))
                    .map(|(u, p)| format_amount(cost::monthly(&p, u), &p.currency))
                    .unwrap_or_default();
                vec![
                    c.display_name.clone(),
                    c.sku.clone(),
                    units.map(|u| u.to_string()).unwrap_or_default(),
                    c.region.clone(),
                    c.state.clone(),
                    month,
                ]
            })
            .collect();
        let grid = self.capacity_grid(
            "capacities",
            &[
                "fabric_studio.capacity.col_name",
                "fabric_studio.capacity.col_sku",
                "fabric_studio.capacity.col_units",
                "fabric_studio.capacity.col_region",
                "fabric_studio.capacity.col_state",
                "fabric_studio.capacity.col_month",
            ],
            rows,
            cx,
        );
        block("fabric_studio.capacity.list_title")
            .child(grid)
            .child(note(t("fabric_studio.capacity.list_note")))
            .when(!complete, |d| {
                d.child(warning(t("fabric_studio.capacity.list_partial")))
            })
    }

    fn render_price_settings(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let region = state
            .capacity()
            .and_then(|c| state.prices.get(&sku::arm_region(&c.region)));
        let loading = state.prices.values().any(|p| p.loading);
        let odd = region
            .and_then(|r| r.prices.as_ref())
            .map(|p| {
                p.odd_meters()
                    .iter()
                    .map(|m| m.meter.clone())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        block("fabric_studio.capacity.prices_title")
            .child(
                row()
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.own_price",
                        &state.fields.own_price,
                        160.0,
                    ))
                    .child(Self::capacity_field(
                        "fabric_studio.capacity.currency",
                        &state.fields.currency,
                        90.0,
                    ))
                    .when(self.is_live(), |d| {
                        d.child(
                            Button::new("fabric-capacity-prices")
                                .small()
                                .outline()
                                .disabled(loading)
                                .label(t("fabric_studio.capacity.read_prices"))
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.load_capacity_prices(cx)),
                                ),
                        )
                    })
                    .child(source_button(
                        "fabric-capacity-price-source",
                        facts::RETAIL_PRICES_URL,
                    )),
            )
            .child(note(t("fabric_studio.capacity.prices_note")))
            .when_some(region.and_then(|r| r.error.as_ref()), |d, e| {
                d.child(warning(price_error_text(e)))
            })
            .when(!odd.is_empty(), |d| {
                d.child(note(tf(
                    "fabric_studio.capacity.odd_meters",
                    &[("meters", odd.join(", ").as_str())],
                )))
            })
    }

    /// Where events come from. Shared by the overview and the chargeback.
    fn render_event_source(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let ready = self.capacity_kql(Read::Windows, cx).is_some() && state.source.is_some();
        let reading = state.reading(Read::Windows) || state.reading(Read::States);
        let feed = state.feed.is_some();
        let this = cx.entity();
        let error = state
            .read_error(Read::Windows)
            .or(state.read_error(Read::States))
            .map(str::to_string);
        let skipped = state.windows.as_ref().map_or(0, |w| w.skipped);
        block("fabric_studio.capacity.events_title")
            .child(note(t("fabric_studio.capacity.events_help")))
            .when(self.is_live(), |d| {
                d.child(
                    self.render_source_fields(
                        "fabric_studio.capacity.events_table",
                        &state.fields.events_table,
                    )
                    .child(
                        Button::new("fabric-capacity-read-events")
                            .small()
                            .outline()
                            .disabled(!ready || reading)
                            .label(t(if reading {
                                "fabric_studio.capacity.reading"
                            } else {
                                "fabric_studio.capacity.read_events"
                            }))
                            .on_click(cx.listener(|this, _, _, cx| this.read_events(cx))),
                    )
                    .child(
                        Button::new("fabric-capacity-open-events")
                            .small()
                            .ghost()
                            .disabled(!ready)
                            .label(t("fabric_studio.capacity.open_kql"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_capacity_kql(Read::Windows, cx)
                            })),
                    )
                    .child(
                        Checkbox::new("fabric-capacity-feed")
                            .checked(feed)
                            .disabled(!ready && !feed)
                            .label(t("fabric_studio.capacity.feed"))
                            .on_click(move |on: &bool, _w, app| {
                                this.update(app, |this, cx| this.set_capacity_feed(*on, cx))
                            }),
                    ),
                )
            })
            .when_some(error, |d, e| {
                d.child(warning(tf(
                    "fabric_studio.capacity.read_failed",
                    &[("error", e.as_str())],
                )))
            })
            .when(skipped > 0, |d| {
                d.child(warning(tf(
                    "fabric_studio.capacity.rows_skipped",
                    &[("count", skipped.to_string().as_str())],
                )))
            })
            .child(row().child(source_button(
                "fabric-capacity-events-source",
                facts::CREATE_STREAM_URL,
            )))
    }

    /// The database select and one table name.
    pub(super) fn render_source_fields(
        &self,
        label: &'static str,
        table: &Entity<InputState>,
    ) -> Div {
        row()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(s(4.0))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.88)))
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.capacity.source_database")),
                    )
                    .child(
                        div().w(s(320.0)).child(
                            Select::new(&self.panels.capacity.source_select)
                                .small()
                                .menu_width(s(420.0)),
                        ),
                    ),
            )
            .child(Self::capacity_field(label, table, 200.0))
    }

    /// Workspaces against a surge protection limit the user enters.
    pub(super) fn render_workspace_caps(&mut self, cx: &mut Context<Self>) -> Div {
        let state = &self.panels.capacity;
        let limit = typed(&state.fields.cap_percent, cx);
        let units = state.capacity().and_then(|c| sku::f_sku_units(&c.sku));
        // Fabric compares any 24 hours; usage is kept by day, so the
        // busiest day stands in for them.
        let mut days: BTreeMap<(String, chrono::NaiveDate), f64> = BTreeMap::new();
        for u in self.selected_usage() {
            let billed = matches!(
                u.billing,
                chargeback::Billing::Capacity | chargeback::Billing::Unknown
            );
            if let (Some(date), true) = (u.date, billed) {
                *days.entry((u.workspace.clone(), date)).or_default() += u.cu_seconds / 3600.0;
            }
        }
        let mut busiest: BTreeMap<String, (chrono::NaiveDate, f64)> = BTreeMap::new();
        for ((workspace, date), hours) in days {
            let entry = busiest.entry(workspace).or_insert((date, hours));
            if hours > entry.1 {
                *entry = (date, hours);
            }
        }
        let mut rows: Vec<(f64, Vec<String>)> = busiest
            .into_iter()
            .filter_map(|(workspace, (date, used))| {
                let cap = workspace_cap(units?, limit?, used)?;
                Some((
                    cap.used_pct,
                    vec![
                        workspace,
                        date.to_string(),
                        cu_hours(cap.used_cu_hours),
                        cu_hours(cap.limit_cu_hours),
                        pct(cap.used_pct),
                    ],
                ))
            })
            .collect();
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        let rows: Vec<Vec<String>> = rows.into_iter().map(|(_, r)| r).collect();
        let field = Self::capacity_field(
            "fabric_studio.capacity.cap_percent",
            &state.fields.cap_percent,
            120.0,
        );
        let mut card = block("fabric_studio.capacity.caps_title")
            .child(note(t("fabric_studio.capacity.caps_help")))
            .child(row().child(field).child(source_button(
                "fabric-capacity-caps-source",
                facts::SURGE_URL,
            )));
        if !rows.is_empty() {
            card = card.child(self.capacity_grid(
                "caps",
                &[
                    "fabric_studio.capacity.col_workspace",
                    "fabric_studio.capacity.col_busiest_day",
                    "fabric_studio.capacity.col_cu_hours",
                    "fabric_studio.capacity.col_limit",
                    "fabric_studio.capacity.col_of_limit",
                ],
                rows,
                cx,
            ));
        }
        card
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_overage_note_needs_a_limit_passed_and_overage_on_for_that_capacity() {
        let read = |enabled| {
            Load::Ready(OverageConfig {
                enabled,
                threshold_cu_hours: None,
            })
        };
        let overage = HashMap::from([
            ("cap-1".to_string(), read(true)),
            ("cap-2".to_string(), read(false)),
        ]);
        let shown = |stage, id: &str| overage_applies(stage, id, &overage);
        assert!(shown(Stage::InteractiveDelay, "CAP-1"));
        assert!(!shown(Stage::Normal, "cap-1"));
        assert!(!shown(Stage::BackgroundRejection, "cap-2"));
        assert!(!shown(Stage::BackgroundRejection, "cap-3"));
    }
}
