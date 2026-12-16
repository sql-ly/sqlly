//! Controls for query modes, the query embedding provider, budgets, cost
//! rates and the winner lane. The plain drafts on the view stay canonical;
//! these entities only mirror them.

use super::*;
use crate::lance::query_input_ui::{embedder_labels, query_mode_labels};

/// Options for the Setup query-mode selector, in `LabQueryMode::ALL` order.
fn lab_query_mode_labels() -> Vec<String> {
    let mut labels = query_mode_labels();
    labels.push(crate::localization::text(
        "lance.search_lab.query_mode_full_text",
    ));
    labels.push(crate::localization::text(
        "lance.search_lab.query_mode_hybrid",
    ));
    labels
}

pub(super) struct LabInputs {
    pub query_mode_select: Entity<SelectState<Vec<String>>>,
    pub query_text_input: Entity<InputState>,
    pub query_record_input: Entity<InputState>,
    pub fts_field_select: Entity<SelectState<Vec<String>>>,
    pub hybrid_vector_input: Entity<InputState>,
    pub rank_constant_input: Entity<InputState>,
    pub setup_query_select: Entity<SelectState<Vec<String>>>,
    pub embedder_select: Entity<SelectState<Vec<String>>>,
    pub embedder_model_input: Entity<InputState>,
    pub latency_budget_input: Entity<InputState>,
    pub cost_budget_input: Entity<InputState>,
    pub budget_currency_input: Entity<InputState>,
    pub rate_provider_input: Entity<InputState>,
    pub rate_model_input: Entity<InputState>,
    pub rate_currency_input: Entity<InputState>,
    pub rate_per_call_input: Entity<InputState>,
    pub rate_per_million_input: Entity<InputState>,
    pub winner_select: Entity<SelectState<Vec<String>>>,
}

impl LabInputs {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<SearchLabView>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Self {
        let placeholder_input =
            |key: &'static str, window: &mut Window, cx: &mut Context<SearchLabView>| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(crate::localization::input_placeholder(window, cx, key))
                })
            };
        let query_mode_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, lab_query_mode_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let query_text_input =
            placeholder_input("lance.search_lab.query_text_placeholder", window, cx);
        let query_record_input =
            placeholder_input("lance.search_lab.query_record_placeholder", window, cx);
        let fts_field_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let hybrid_vector_input =
            placeholder_input("lance.search_lab.hybrid_vector_placeholder", window, cx);
        let rank_constant_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(sqlly_retrieval::DEFAULT_RRF_RANK_CONSTANT.to_string())
        });
        let setup_query_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let embedder_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, embedder_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let embedder_model_input =
            placeholder_input("lance.search_lab.embedder_model_placeholder", window, cx);
        let latency_budget_input =
            placeholder_input("lance.search_lab.latency_budget_placeholder", window, cx);
        let cost_budget_input =
            placeholder_input("lance.search_lab.cost_budget_placeholder", window, cx);
        let budget_currency_input =
            placeholder_input("lance.search_lab.budget_currency_placeholder", window, cx);
        let rate_provider_input =
            placeholder_input("lance.search_lab.rate_provider_placeholder", window, cx);
        let rate_model_input =
            placeholder_input("lance.search_lab.rate_model_placeholder", window, cx);
        let rate_currency_input =
            placeholder_input("lance.search_lab.rate_currency_placeholder", window, cx);
        let rate_per_call_input =
            placeholder_input("lance.search_lab.rate_per_call_placeholder", window, cx);
        let rate_per_million_input =
            placeholder_input("lance.search_lab.rate_per_million_placeholder", window, cx);
        let winner_select = cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));

        subscriptions.push(lab_select_subscription(
            &query_mode_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(mode) = LabQueryMode::from_index(index) {
                    this.query_draft.mode = mode;
                    this.validation = None;
                }
            },
        ));
        for (input, record) in [(&query_text_input, false), (&query_record_input, true)] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change if !this.syncing_controls => {
                        let value = input.read(cx).value().to_string();
                        if record {
                            this.query_draft.record_id = value;
                        } else {
                            this.query_draft.text = value;
                        }
                    }
                    InputEvent::PressEnter { .. } => this.add_query(cx),
                    _ => {}
                },
            ));
        }
        subscriptions.push(lab_select_subscription(
            &fts_field_select,
            window,
            cx,
            |this, index, _cx| {
                this.query_draft.fts_field = this.draft.full_text_fields.get(index).cloned();
                this.validation = None;
            },
        ));
        for (input, vector) in [(&hybrid_vector_input, true), (&rank_constant_input, false)] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change if !this.syncing_controls => {
                        let value = input.read(cx).value().to_string();
                        if vector {
                            this.query_draft.vector_json = value;
                        } else {
                            this.query_draft.rank_constant = value;
                        }
                    }
                    InputEvent::PressEnter { .. } => this.add_query(cx),
                    _ => {}
                },
            ));
        }
        subscriptions.push(lab_select_subscription(
            &setup_query_select,
            window,
            cx,
            |this, index, _cx| {
                this.setup_query = this
                    .draft
                    .suite
                    .queries
                    .get(index)
                    .map(|query| query.id.as_str().to_owned());
            },
        ));
        subscriptions.push(lab_select_subscription(
            &embedder_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(kind) = EmbedderKind::from_index(index) {
                    this.set_embedder_kind(kind);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &embedder_model_input,
            window,
            |this, input, event: &InputEvent, _window, cx| {
                if matches!(event, InputEvent::Change) && !this.syncing_controls {
                    this.embedder_draft.model_name = input.read(cx).value().to_string();
                    cx.notify();
                }
            },
        ));
        for (input, field) in [
            (&latency_budget_input, 0),
            (&cost_budget_input, 1),
            (&budget_currency_input, 2),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::Change) && !this.syncing_controls {
                        let value = input.read(cx).value().to_string();
                        match field {
                            0 => this.budget_draft.latency_p95_ms = value,
                            1 => this.budget_draft.max_external_cost = value,
                            _ => this.budget_draft.currency = value,
                        }
                        this.apply_budget_draft(cx);
                    }
                },
            ));
        }
        for input in [
            &rate_provider_input,
            &rate_model_input,
            &rate_currency_input,
            &rate_per_call_input,
            &rate_per_million_input,
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _input, event: &InputEvent, _window, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.add_cost_rate(cx);
                    }
                },
            ));
        }
        subscriptions.push(lab_select_subscription(
            &winner_select,
            window,
            cx,
            |this, index, _cx| {
                this.winner_lane = this.lane_rows.get(index).map(|row| row.lane_id.clone());
            },
        ));
        Self {
            query_mode_select,
            query_text_input,
            query_record_input,
            fts_field_select,
            hybrid_vector_input,
            rank_constant_input,
            setup_query_select,
            embedder_select,
            embedder_model_input,
            latency_budget_input,
            cost_budget_input,
            budget_currency_input,
            rate_provider_input,
            rate_model_input,
            rate_currency_input,
            rate_per_call_input,
            rate_per_million_input,
            winner_select,
        }
    }

    pub fn rate_draft(&self, cx: &App) -> CostRateDraft {
        let value = |input: &Entity<InputState>| input.read(cx).value().to_string();
        CostRateDraft {
            provider: value(&self.rate_provider_input),
            model: value(&self.rate_model_input),
            currency: value(&self.rate_currency_input),
            per_call: value(&self.rate_per_call_input),
            per_million_tokens: value(&self.rate_per_million_input),
        }
    }
}
