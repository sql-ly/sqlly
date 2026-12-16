//! The Trade-offs tab: per-lane latency, quality, measured external cost and
//! budgets, the user's cost rates, the winner, and the latency-vs-quality
//! chart with its list alternative.

use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::beside_inputs;
use gpui::canvas;

use super::chart::paint_tradeoff_chart;
use super::*;

fn section(title_key: &'static str) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(6.0)))
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(8.0)))
        .border_b_1()
        .border_color(Theme::border())
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.9)))
                .child(crate::localization::text(title_key)),
        )
}

fn small(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.8)))
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

impl SearchLabView {
    pub(super) fn render_tradeoffs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        // Its own scroll handle, so Promote preset can bring its question
        // and receipt into view.
        let mut body = div()
            .id("search-lab-tradeoffs-scroll")
            .flex()
            .flex_col()
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.tradeoffs_scroll)
            .child(self.render_cost_rates(cx));
        if self.history.selected().is_none() {
            body = body.child(if self.run_operation.is_active() {
                self.render_run_operation(cx)
            } else {
                self.render_empty("lance.search_lab.tradeoffs_empty")
            });
        } else {
            body = body
                .child(self.render_lane_summary(cx))
                .child(self.render_winner())
                .child(self.render_chart())
                .child(
                    div()
                        .pb(px(Theme::scaled(12.0)))
                        .child(self.render_export_and_promote(cx)),
                );
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .border_b_1()
                    .border_color(Theme::border())
                    .child(self.render_result_toolbar(cx)),
            )
            .child(div().flex_1().min_h_0().relative().child(body).child(
                gpui_component::scroll::Scrollbar::vertical(&self.tradeoffs_scroll),
            ))
            .into_any_element()
    }

    fn render_cost_rates(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let rates = self.cost_rates.rates.iter().map(|rate| {
            let price = |value: Option<f64>| {
                value.map_or_else(
                    || crate::localization::text("lance.search_lab.rate_unpriced"),
                    |value| format!("{value}"),
                )
            };
            small(crate::localization::format(
                "lance.search_lab.rate_entry",
                &[
                    ("provider", &rate.provider),
                    ("model", &rate.model),
                    ("currency", &rate.currency),
                    ("per_call", &price(rate.per_call)),
                    ("per_million", &price(rate.per_million_input_tokens)),
                ],
            ))
        });
        let input = |key: &'static str, state: &Entity<InputState>, width: f32| {
            field(
                key,
                Input::new(state)
                    .w(px(Theme::scaled(width)))
                    .into_any_element(),
            )
        };
        section("lance.search_lab.cost_rates_title")
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(input(
                        "lance.search_lab.rate_provider_label",
                        &self.inputs.rate_provider_input,
                        170.0,
                    ))
                    .child(input(
                        "lance.search_lab.rate_model_label",
                        &self.inputs.rate_model_input,
                        150.0,
                    ))
                    .child(input(
                        "lance.search_lab.rate_currency_label",
                        &self.inputs.rate_currency_input,
                        70.0,
                    ))
                    .child(input(
                        "lance.search_lab.rate_per_call_label",
                        &self.inputs.rate_per_call_input,
                        100.0,
                    ))
                    .child(input(
                        "lance.search_lab.rate_per_million_label",
                        &self.inputs.rate_per_million_input,
                        120.0,
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-add-rate")
                            .label(crate::localization::text(
                                "lance.search_lab.add_rate_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.add_cost_rate(cx))),
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-rate-from-model")
                            .disabled_edged(self.draft.frozen_query_model().is_none())
                            .label(crate::localization::text(
                                "lance.search_lab.rate_from_model_button",
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.prefill_rate_from_embedder(window, cx)
                            })),
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-clear-rates")
                            .disabled_edged(self.cost_rates.rates.is_empty())
                            .label(crate::localization::text(
                                "lance.search_lab.clear_rates_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.clear_cost_rates(cx))),
                    )),
            )
            .children(rates)
            .children(self.rate_store_error.as_ref().map(|error| {
                status_detail(
                    "lance.search_lab.rates_save_failed",
                    &crate::localization::message(error),
                    Theme::error(),
                )
            }))
            .child(small(crate::localization::text(
                "lance.search_lab.cost_rates_note",
            )))
            .into_any_element()
    }

    fn render_lane_summary(&self, cx: &App) -> AnyElement {
        let (total, currency) = lab_cost_model::aggregate_cost(&self.lane_rows);
        let aggregate = match (total.value, currency) {
            (Some(value), Some(currency)) => crate::localization::format(
                "lance.search_lab.aggregate_cost",
                &[
                    ("cost", &trimmed_decimal(value, 6)),
                    ("currency", &currency),
                ],
            ),
            (Some(value), None) => crate::localization::format(
                "lance.search_lab.aggregate_cost_no_currency",
                &[("cost", &trimmed_decimal(value, 6))],
            ),
            (None, _) => crate::localization::format(
                "lance.search_lab.aggregate_cost_unavailable",
                &[("reason", total.reason.as_deref().unwrap_or_default())],
            ),
        };
        section("lance.search_lab.lanes_title")
            .child(
                // As tall as the lanes need (a two-lane run is two rows),
                // at most 190 points.
                match &self.lane_grid {
                    Some(grid) => div()
                        .h(px(crate::lance::view_support::content_height(
                            grid,
                            Theme::scaled(190.0),
                            cx,
                        )))
                        .flex()
                        .flex_col()
                        .child(div().flex_1().min_h_0().child(grid.clone()))
                        .into_any_element(),
                    None => self.render_empty("lance.search_lab.lanes_empty"),
                },
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .child(aggregate),
            )
            .child(small(crate::localization::text(
                "lance.search_lab.budget_status_note",
            )))
            .into_any_element()
    }

    fn render_winner(&self) -> AnyElement {
        let recommended = lab_cost_model::recommended_winner(&self.lane_rows);
        section("lance.search_lab.winner_title")
            .child(div().text_size(px(Theme::font_size_ratio(0.85))).child(
                recommended.map_or_else(
                    || crate::localization::text("lance.search_lab.winner_none"),
                    |row| {
                        crate::localization::format(
                            "lance.search_lab.winner_recommended",
                            &[("lane", &lane_display_name(&row.lane_id))],
                        )
                    },
                ),
            ))
            .child(field(
                "lance.search_lab.winner_label",
                Select::new(&self.inputs.winner_select)
                    .w(px(Theme::scaled(200.0)))
                    .into_any_element(),
            ))
            .child(small(crate::localization::text(
                "lance.search_lab.winner_note",
            )))
            .into_any_element()
    }

    fn render_chart(&self) -> AnyElement {
        let list = self.tradeoff_points.iter().map(|point| {
            small(crate::localization::format(
                if point.incomplete {
                    "lance.search_lab.chart_point_incomplete"
                } else {
                    "lance.search_lab.chart_point"
                },
                &[
                    ("label", &point.label),
                    (
                        "latency",
                        &crate::lance::view_support::ms_text(point.latency_ms),
                    ),
                    ("quality", &format!("{:.4}", point.quality)),
                ],
            ))
        });
        let excluded = self.tradeoff_excluded.iter().map(|entry| {
            small(crate::localization::format(
                "lance.search_lab.chart_excluded",
                &[
                    ("label", &entry.label),
                    ("reason", &crate::localization::message(&entry.reason)),
                ],
            ))
        });
        let chart = if self.tradeoff_points.is_empty() {
            self.render_empty("lance.search_lab.chart_empty")
        } else {
            let points = Arc::clone(&self.tradeoff_points);
            div()
                .h(px(Theme::scaled(240.0)))
                .min_w(px(Theme::scaled(260.0)))
                .child(
                    canvas(
                        |_, _, _| (),
                        move |bounds, (), window, cx| {
                            paint_tradeoff_chart(bounds, &points, window, cx)
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        };
        section("lance.search_lab.chart_title")
            .child(small(crate::localization::text(
                "lance.search_lab.chart_note",
            )))
            .child(chart)
            .children(list)
            .children(excluded)
            .into_any_element()
    }
}
