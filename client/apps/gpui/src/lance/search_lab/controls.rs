//! Controls for query modes, the query embedding provider, budgets, cost
//! rates and the winner lane. The plain drafts on the view stay canonical;
//! these entities only mirror them.

use super::*;
use crate::lance::query_input_ui::{embedder_labels, query_mode_labels};
use crate::lance::view_model::{HybridFusionKind, RerankerKind};

fn lab_fusion_strategy_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.search.hybrid.fusion_rrf"),
        crate::localization::text("lance.search.hybrid.fusion_linear"),
    ]
}

fn lab_reranker_labels() -> Vec<String> {
    vec![
        crate::localization::text("lance.search.hybrid.reranker_none"),
        crate::localization::text("lance.search.hybrid.reranker_cohere"),
        crate::localization::text("lance.search.hybrid.reranker_jina"),
        crate::localization::text("lance.search.hybrid.reranker_bge"),
        crate::localization::text("lance.search.hybrid.reranker_cross_encoder"),
    ]
}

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
    pub fusion_strategy_select: Entity<SelectState<Vec<String>>>,
    pub rank_constant_input: Entity<InputState>,
    pub linear_weight_input: Entity<InputState>,
    pub reranker_select: Entity<SelectState<Vec<String>>>,
    pub reranker_endpoint_input: Entity<InputState>,
    pub reranker_model_input: Entity<InputState>,
    pub reranker_top_n_input: Entity<InputState>,
    pub reranker_api_key_input: Entity<InputState>,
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
        let fusion_strategy_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, lab_fusion_strategy_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let rank_constant_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(sqlly_retrieval::DEFAULT_RRF_RANK_CONSTANT.to_string())
        });
        let linear_weight_input =
            cx.new(|cx| InputState::new(window, cx).default_value("0.5".to_string()));
        let reranker_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, lab_reranker_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let reranker_endpoint_input = placeholder_input(
            "lance.search.hybrid.reranker_endpoint_placeholder",
            window,
            cx,
        );
        let reranker_model_input =
            placeholder_input("lance.search.hybrid.reranker_model_placeholder", window, cx);
        let reranker_top_n_input =
            placeholder_input("lance.search.hybrid.reranker_top_n_placeholder", window, cx);
        let reranker_api_key_input = cx.new(|cx| {
            InputState::new(window, cx).masked(true).placeholder(
                crate::localization::input_placeholder(
                    window,
                    cx,
                    "lance.search.hybrid.reranker_api_key_placeholder",
                ),
            )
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
        subscriptions.push(lab_select_subscription(
            &fusion_strategy_select,
            window,
            cx,
            |this, index, _cx| {
                if let Some(kind) = HybridFusionKind::from_index(index) {
                    this.query_draft.fusion_kind = kind;
                    this.validation = None;
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                if this.syncing_controls {
                    return;
                }
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                let Some(kind) = select
                    .read(cx)
                    .selected_index(cx)
                    .and_then(|index| RerankerKind::from_index(index.row))
                else {
                    return;
                };
                if this.query_draft.reranker_kind == kind {
                    return;
                }
                this.query_draft.reranker_kind = kind;
                // A typed key belongs to the provider it was typed for.
                this.query_draft.reranker_api_key.clear();
                let (endpoint, model) = kind.target_after_switch();
                this.query_draft.reranker_endpoint.clone_from(&endpoint);
                this.query_draft.reranker_model.clone_from(&model);
                let shown = [
                    (this.inputs.reranker_api_key_input.clone(), String::new()),
                    (this.inputs.reranker_endpoint_input.clone(), endpoint),
                    (this.inputs.reranker_model_input.clone(), model),
                ];
                this.syncing_controls = true;
                for (input, value) in shown {
                    input.update(cx, |input, cx| input.set_value(value, window, cx));
                }
                this.syncing_controls = false;
                this.validation = None;
                cx.notify();
            },
        ));
        for (input, slot) in [
            (&hybrid_vector_input, 0),
            (&rank_constant_input, 1),
            (&linear_weight_input, 2),
            (&reranker_endpoint_input, 3),
            (&reranker_model_input, 4),
            (&reranker_top_n_input, 5),
            (&reranker_api_key_input, 6),
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                move |this, input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change if !this.syncing_controls => {
                        let value = input.read(cx).value().to_string();
                        match slot {
                            0 => this.query_draft.vector_json = value,
                            1 => this.query_draft.rank_constant = value,
                            2 => this.query_draft.linear_weight = value,
                            3 => this.query_draft.reranker_endpoint = value,
                            4 => this.query_draft.reranker_model = value,
                            5 => this.query_draft.reranker_top_n = value,
                            _ => this.query_draft.reranker_api_key = value,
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
            fusion_strategy_select,
            rank_constant_input,
            linear_weight_input,
            reranker_select,
            reranker_endpoint_input,
            reranker_model_input,
            reranker_top_n_input,
            reranker_api_key_input,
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

/// Per-lane hybrid fusion and reranker metadata controls for comparing RRF vs
/// Linear vs Reranked lanes side-by-side in Setup.
pub(super) struct LaneHybridControls {
    pub fusion_select: Entity<SelectState<Vec<String>>>,
    pub rank_constant_input: Entity<InputState>,
    pub linear_weight_input: Entity<InputState>,
    pub reranker_select: Entity<SelectState<Vec<String>>>,
    pub reranker_model_input: Entity<InputState>,
    pub reranker_endpoint_input: Entity<InputState>,
    pub reranker_top_n_input: Entity<InputState>,
}

fn reranker_kind_from_provider(provider: Option<&str>) -> RerankerKind {
    match provider.map(|p| p.trim().to_ascii_lowercase()).as_deref() {
        Some("cohere") => RerankerKind::Cohere,
        Some("jina") => RerankerKind::Jina,
        Some("bge" | "bge_local") => RerankerKind::Bge,
        Some("cross_encoder" | "cross_encoder_compatible") => RerankerKind::CrossEncoder,
        _ => RerankerKind::None,
    }
}

impl LaneHybridControls {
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
        let fusion_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, lab_fusion_strategy_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let rank_constant_input = cx.new(|cx| {
            InputState::new(window, cx)
                .default_value(sqlly_retrieval::DEFAULT_RRF_RANK_CONSTANT.to_string())
        });
        let linear_weight_input =
            cx.new(|cx| InputState::new(window, cx).default_value("0.5".to_string()));
        let reranker_select = cx.new(|cx| {
            SelectState::new(
                crate::localization::select_labels(window, cx, lab_reranker_labels),
                Some(IndexPath::new(0)),
                window,
                cx,
            )
        });
        let reranker_model_input =
            placeholder_input("lance.search.hybrid.reranker_model_placeholder", window, cx);
        let reranker_endpoint_input = placeholder_input(
            "lance.search.hybrid.reranker_endpoint_placeholder",
            window,
            cx,
        );
        let reranker_top_n_input =
            placeholder_input("lance.search.hybrid.reranker_top_n_placeholder", window, cx);

        subscriptions.push(lab_select_subscription(
            &fusion_select,
            window,
            cx,
            |this, index, cx| {
                let Some(kind) = HybridFusionKind::from_index(index) else {
                    return;
                };
                let result = match kind {
                    HybridFusionKind::Rrf => {
                        let k = this
                            .lane_hybrid
                            .rank_constant_input
                            .read(cx)
                            .value()
                            .to_string();
                        this.draft.set_lane_fusion_rrf(this.selected_lane, &k)
                    }
                    HybridFusionKind::Linear => {
                        let weight = this
                            .lane_hybrid
                            .linear_weight_input
                            .read(cx)
                            .value()
                            .to_string();
                        this.draft
                            .set_lane_fusion_linear(this.selected_lane, &weight)
                    }
                };
                match result {
                    Ok(()) => this.validation = None,
                    Err(error) => this.validation = Some(error),
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &rank_constant_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change if !this.syncing_controls => {
                    let value = input.read(cx).value().to_string();
                    match this.draft.set_lane_fusion_rrf(this.selected_lane, &value) {
                        Ok(()) => this.validation = None,
                        Err(error) => this.validation = Some(error),
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.run_experiment(cx),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &linear_weight_input,
            window,
            |this, input, event: &InputEvent, _window, cx| match event {
                InputEvent::Change if !this.syncing_controls => {
                    let value = input.read(cx).value().to_string();
                    match this
                        .draft
                        .set_lane_fusion_linear(this.selected_lane, &value)
                    {
                        Ok(()) => this.validation = None,
                        Err(error) => this.validation = Some(error),
                    }
                    cx.notify();
                }
                InputEvent::PressEnter { .. } => this.run_experiment(cx),
                _ => {}
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &reranker_select,
            window,
            |this, select, event: &SelectEvent<Vec<String>>, window, cx| {
                if this.syncing_controls {
                    return;
                }
                let SelectEvent::Confirm(Some(_)) = event else {
                    return;
                };
                let Some(index) = select.read(cx).selected_index(cx).map(|i| i.row) else {
                    return;
                };
                let Some(kind) = RerankerKind::from_index(index) else {
                    return;
                };
                this.apply_lane_reranker_kind(kind, window, cx);
                cx.notify();
            },
        ));
        for input in [
            &reranker_model_input,
            &reranker_endpoint_input,
            &reranker_top_n_input,
        ] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _input, event: &InputEvent, _window, cx| match event {
                    InputEvent::Change if !this.syncing_controls => {
                        this.apply_lane_reranker_fields(cx);
                        cx.notify();
                    }
                    InputEvent::PressEnter { .. } => this.run_experiment(cx),
                    _ => {}
                },
            ));
        }

        Self {
            fusion_select,
            rank_constant_input,
            linear_weight_input,
            reranker_select,
            reranker_model_input,
            reranker_endpoint_input,
            reranker_top_n_input,
        }
    }

    pub fn sync_from(
        &self,
        settings: &search_lab_model::LaneHybridSettings,
        window: &mut Window,
        cx: &mut Context<SearchLabView>,
    ) {
        let fusion_index = match settings.fusion_strategy {
            sqlly_retrieval::HybridFusionStrategy::Rrf => 0,
            sqlly_retrieval::HybridFusionStrategy::Linear => 1,
        };
        self.fusion_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(fusion_index)), window, cx);
        });
        self.rank_constant_input.update(cx, |input, cx| {
            input.set_value(settings.rank_constant.to_string(), window, cx);
        });
        self.linear_weight_input.update(cx, |input, cx| {
            input.set_value(format!("{:.2}", settings.linear_weight), window, cx);
        });
        let kind = reranker_kind_from_provider(
            settings
                .reranker
                .as_ref()
                .map(|meta| meta.provider.as_str()),
        );
        self.reranker_select.update(cx, |select, cx| {
            select.set_selected_index(Some(IndexPath::new(kind.index())), window, cx);
        });
        let model = settings
            .reranker
            .as_ref()
            .map(|meta| meta.model.clone())
            .unwrap_or_default();
        let endpoint = settings
            .reranker
            .as_ref()
            .and_then(|meta| meta.endpoint.clone())
            .unwrap_or_default();
        let top_n = settings
            .reranker
            .as_ref()
            .and_then(|meta| meta.top_n)
            .map(|n| n.to_string())
            .unwrap_or_default();
        self.reranker_model_input.update(cx, |input, cx| {
            input.set_value(model, window, cx);
        });
        self.reranker_endpoint_input.update(cx, |input, cx| {
            input.set_value(endpoint, window, cx);
        });
        self.reranker_top_n_input.update(cx, |input, cx| {
            input.set_value(top_n, window, cx);
        });
    }
}

impl SearchLabView {
    pub(super) fn apply_lane_reranker_kind(
        &mut self,
        kind: RerankerKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if kind == RerankerKind::None {
            match self.draft.set_lane_reranker(self.selected_lane, None) {
                Ok(()) => this_clear_validation(self),
                Err(error) => self.validation = Some(error),
            }
            return;
        }
        let controls = &self.lane_hybrid;
        let model_input = controls.reranker_model_input.clone();
        let endpoint_input = controls.reranker_endpoint_input.clone();
        let (endpoint, model) = kind.target_after_switch();
        self.syncing_controls = true;
        model_input.update(cx, |input, cx| input.set_value(model, window, cx));
        endpoint_input.update(cx, |input, cx| input.set_value(endpoint, window, cx));
        self.syncing_controls = false;
        self.apply_lane_reranker_fields(cx);
    }

    pub(super) fn apply_lane_reranker_fields(&mut self, cx: &mut Context<Self>) {
        let kind = self
            .lane_hybrid
            .reranker_select
            .read(cx)
            .selected_index(cx)
            .and_then(|idx| RerankerKind::from_index(idx.row))
            .unwrap_or(RerankerKind::None);
        let model = self
            .lane_hybrid
            .reranker_model_input
            .read(cx)
            .value()
            .to_string();
        let endpoint = self
            .lane_hybrid
            .reranker_endpoint_input
            .read(cx)
            .value()
            .to_string();
        let top_n = self
            .lane_hybrid
            .reranker_top_n_input
            .read(cx)
            .value()
            .to_string();
        let parsed =
            search_lab_model::parse_lane_reranker(kind.provider_name(), &model, &endpoint, &top_n);
        match parsed.and_then(|meta| self.draft.set_lane_reranker(self.selected_lane, meta)) {
            Ok(()) => self.validation = None,
            Err(error) => self.validation = Some(error),
        }
    }
}

fn this_clear_validation(view: &mut SearchLabView) {
    view.validation = None;
}
