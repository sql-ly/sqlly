//! The AI cost view: an estimate from Microsoft's published rates.

use sqlly_fabric::agents::cost::{AiFeature, RATES_READ_ON, Usage, estimate};
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};

use super::*;

pub(super) struct CostState {
    feature: AiFeature,
    input: Entity<InputState>,
    cached: Entity<InputState>,
    output: Entity<InputState>,
    requests: Entity<InputState>,
    capacity: Entity<InputState>,
    price: Entity<InputState>,
    currency: Entity<InputState>,
    _subscriptions: Vec<Subscription>,
}

impl CostState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let mut subscriptions = Vec::new();
        let mut field = |value: &'static str| {
            let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
            subscriptions.push(
                cx.subscribe_in(&input, window, |_, _, ev: &InputEvent, _, cx| {
                    if let InputEvent::Change = ev {
                        cx.notify();
                    }
                }),
            );
            input
        };
        // Microsoft's own example request, asked a hundred times.
        let input = field("2000");
        let cached = field("0");
        let output = field("500");
        let requests = field("100");
        let capacity = field("");
        let price = field("");
        let currency = field("USD");
        Self {
            feature: AiFeature::Copilot,
            input,
            cached,
            output,
            requests,
            capacity,
            price,
            currency,
            _subscriptions: subscriptions,
        }
    }

    fn numbers(&self, cx: &App) -> Result<Numbers, ()> {
        let text = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let usage = Usage {
            input_tokens: whole_number(&text(&self.input))?,
            cached_tokens: whole_number(&text(&self.cached))?,
            output_tokens: whole_number(&text(&self.output))?,
            requests: whole_number(&text(&self.requests))?,
        };
        Ok((
            usage,
            optional_number(&text(&self.capacity))?,
            optional_number(&text(&self.price))?,
        ))
    }
}

/// Tokens and requests, the capacity's size and the price per CU hour.
type Numbers = (Usage, Option<f64>, Option<f64>);

/// A non-negative number, `None` for an empty field, `Err` for anything else.
fn optional_number(text: &str) -> Result<Option<f64>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<f64>()
        .ok()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(Some)
        .ok_or(())
}

fn whole_number(text: &str) -> Result<u64, ()> {
    text.trim().replace([',', ' '], "").parse().map_err(|_| ())
}

impl FabricStudioView {
    /// The workspace whose capacity pays: that of the chosen agent, server
    /// or item, in this order.
    fn agents_workspace(&self) -> Option<String> {
        let agents = &self.panels.agents;
        [agents.agent.as_ref(), agents.server.as_ref()]
            .into_iter()
            .filter_map(|url| agents.server_at(url)?.item)
            .chain(self.state.selected.clone())
            .map(|key| key.workspace_id)
            .next()
    }

    pub(super) fn render_agents_cost(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let cost = &self.panels.agents.cost;
        let feature = cost.feature;
        let this = cx.entity();
        let field = |label: &'static str, input: &Entity<InputState>| {
            div()
                .flex()
                .flex_col()
                .gap(s(4.0))
                .w(s(180.0))
                .child(div().text_color(Theme::text_dim()).child(t(label)))
                .child(Input::new(input).small())
        };
        let mut col = div()
            .flex()
            .flex_col()
            .pb(s(16.0))
            .child(dim_text(t("fabric_studio.agents.cost_intro")))
            .child(padded(div().flex().flex_row().child(segmented_control(
                "fabric-agents-cost-feature",
                AiFeature::ALL.map(|f| (f, feature_label(f))),
                feature,
                move |feature, _, app| {
                    this.update(app, |this, cx| {
                        this.panels.agents.cost.feature = feature;
                        cx.notify();
                    });
                },
            ))))
            .child(padded(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(s(12.0))
                    .child(field("fabric_studio.agents.cost_input", &cost.input))
                    .child(field("fabric_studio.agents.cost_cached", &cost.cached))
                    .child(field("fabric_studio.agents.cost_output", &cost.output))
                    .child(field("fabric_studio.agents.cost_requests", &cost.requests))
                    .child(field("fabric_studio.agents.cost_capacity", &cost.capacity))
                    .child(field("fabric_studio.agents.cost_price", &cost.price))
                    .child(field("fabric_studio.agents.cost_currency", &cost.currency)),
            ));
        let numbers = cost.numbers(cx);
        let currency = cost.currency.read(cx).value().trim().to_string();
        let Ok((usage, capacity, price)) = numbers else {
            return col
                .child(
                    dim_text(t("fabric_studio.agents.cost_bad_number")).text_color(Theme::error()),
                )
                .into_any_element();
        };
        let typed = price.map(|per_cu_hour| CuPrice {
            per_cu_hour,
            currency,
            region: String::new(),
            source: PriceSource::Entered,
        });
        let own = typed.is_some();
        // `price` is only `None` for an empty field: other text ended above.
        let found = if own {
            None
        } else {
            self.agents_workspace()
                .and_then(|id| self.workspace_price(&id, cx))
        };
        let price = typed.or_else(|| found.as_ref().map(|f| f.price.clone()));
        let result = estimate(feature, usage, capacity, price.as_ref());
        let rate = feature.rate();
        let mut rows = vec![
            (
                "fabric_studio.agents.cost_cu_seconds",
                format!("{:.1}", result.cu_seconds),
            ),
            (
                "fabric_studio.agents.cost_smoothed",
                format!("{:.4}", result.smoothed_cu),
            ),
        ];
        if let Some(share) = result.capacity_share {
            rows.push((
                "fabric_studio.agents.cost_share",
                format!("{:.3}%", share * 100.0),
            ));
        }
        if let Some((amount, currency)) = &result.amount {
            rows.push((
                if own {
                    "fabric_studio.agents.cost_amount"
                } else {
                    "fabric_studio.agents.cost_amount_capacity"
                },
                format!("{amount:.4} {currency}"),
            ));
        }
        rows.push((
            "fabric_studio.agents.cost_operation",
            rate.operation.to_string(),
        ));
        let mut facts = div().px(s(16.0)).flex().flex_col();
        for (label, value) in rows {
            facts = facts.child(self.fact_row(t(label), value, false, None, cx));
        }
        facts = facts.child(self.fact_row(
            t("fabric_studio.agents.cost_source"),
            rate.source.to_string(),
            true,
            Some("fabric-agents-copy-cost-source"),
            cx,
        ));
        let source = match found {
            Some(found) => found.source.to_vec(),
            None if own => Vec::new(),
            None => vec![t("fabric_studio.capacity.price_unknown_here")],
        };
        col = col
            .child(heading(t("fabric_studio.agents.cost_result_title")))
            .child(facts)
            .children(source.into_iter().map(dim_text))
            .child(dim_text(tf(
                "fabric_studio.agents.cost_rate_line",
                &[
                    ("input", rate.input.to_string().as_str()),
                    ("cached", rate.cached_input.to_string().as_str()),
                    ("output", rate.output.to_string().as_str()),
                    ("date", RATES_READ_ON),
                ],
            )))
            .child(dim_text(t("fabric_studio.agents.cost_estimate_note")));
        if feature.runs_billed_queries() {
            col = col.child(dim_text(t("fabric_studio.agents.cost_queries_note")));
        }
        col.into_any_element()
    }
}

fn feature_label(feature: AiFeature) -> String {
    t(match feature {
        AiFeature::Copilot => "fabric_studio.agents.feature_copilot",
        AiFeature::DataAgent => "fabric_studio.agents.feature_data_agent",
        AiFeature::FunctionsMini => "fabric_studio.agents.feature_functions_mini",
        AiFeature::FunctionsLarge => "fabric_studio.agents.feature_functions_large",
        AiFeature::Embeddings => "fabric_studio.agents.feature_embeddings",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_price_that_is_not_a_number_is_not_read_as_zero() {
        assert_eq!(optional_number(" "), Ok(None));
        assert_eq!(optional_number("0.18"), Ok(Some(0.18)));
        for bad in ["-1", "free", "NaN", "inf"] {
            assert_eq!(optional_number(bad), Err(()), "{bad}");
        }
        assert_eq!(whole_number("1,000"), Ok(1_000));
        assert!(whole_number("-5").is_err());
    }
}
