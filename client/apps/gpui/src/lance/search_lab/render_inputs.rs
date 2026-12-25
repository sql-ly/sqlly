//! Setup-tab panels: text-to-vector, similar-to-row, full-text and hybrid
//! queries, the query embedding provider, and experiment budgets.

use super::*;
use crate::lance::query_input_ui::embedder_panel;
use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::beside_inputs;

fn panel_box() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(6.0)))
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(8.0)))
        .border_t_1()
        .border_color(Theme::border())
}

fn panel_title(key: &'static str) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(crate::localization::text(key))
        .into_any_element()
}

fn control_row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
}

fn dim_note(text: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.8)))
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

impl SearchLabView {
    pub(super) fn render_query_inputs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mode = self.query_draft.mode;
        let mut row = control_row().child(field(
            "lance.search_lab.query_mode_label",
            Select::new(&self.inputs.query_mode_select)
                .w(px(Theme::scaled(170.0)))
                .into_any_element(),
        ));
        if mode.uses_fts_field() {
            row = row.child(field(
                "lance.search_lab.fts_field_label",
                Select::new(&self.inputs.fts_field_select)
                    .w(px(Theme::scaled(180.0)))
                    .disabled(self.draft.full_text_fields.is_empty())
                    .into_any_element(),
            ));
        }
        row = row.child(if mode.uses_text() {
            field(
                "lance.search_lab.query_text_label",
                Input::new(&self.inputs.query_text_input)
                    .w(px(Theme::scaled(320.0)))
                    .into_any_element(),
            )
        } else {
            field(
                "lance.search_lab.query_record_label",
                Input::new(&self.inputs.query_record_input)
                    .w(px(Theme::scaled(200.0)))
                    .into_any_element(),
            )
        });
        if mode == LabQueryMode::Hybrid {
            row = row
                .child(field(
                    "lance.search_lab.hybrid_vector_label",
                    Input::new(&self.inputs.hybrid_vector_input)
                        .w(px(Theme::scaled(260.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.hybrid.fusion_strategy_label",
                    Select::new(&self.inputs.fusion_strategy_select)
                        .w(px(Theme::scaled(160.0)))
                        .into_any_element(),
                ))
                .child(match self.query_draft.fusion_kind {
                    crate::lance::view_model::HybridFusionKind::Rrf => field(
                        "lance.search_lab.rank_constant_label",
                        Input::new(&self.inputs.rank_constant_input)
                            .w(px(Theme::scaled(80.0)))
                            .into_any_element(),
                    ),
                    crate::lance::view_model::HybridFusionKind::Linear => field(
                        "lance.search.hybrid.vector_weight_label",
                        Input::new(&self.inputs.linear_weight_input)
                            .w(px(Theme::scaled(100.0)))
                            .into_any_element(),
                    ),
                })
                .child(field(
                    "lance.search.hybrid.reranker_label",
                    Select::new(&self.inputs.reranker_select)
                        .w(px(Theme::scaled(150.0)))
                        .into_any_element(),
                ));
            if self.query_draft.reranker_kind != crate::lance::view_model::RerankerKind::None {
                row = row
                    .child(field(
                        "lance.search.hybrid.reranker_endpoint_label",
                        Input::new(&self.inputs.reranker_endpoint_input)
                            .w(px(Theme::scaled(200.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search.hybrid.reranker_model_label",
                        Input::new(&self.inputs.reranker_model_input)
                            .w(px(Theme::scaled(180.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search.hybrid.reranker_top_n_label",
                        Input::new(&self.inputs.reranker_top_n_input)
                            .w(px(Theme::scaled(80.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search.hybrid.reranker_api_key_label",
                        Input::new(&self.inputs.reranker_api_key_input)
                            .mask_toggle()
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ));
            }
        }
        if mode == LabQueryMode::SimilarToRow {
            row = row.child(beside_inputs(
                Checkbox::new("search-lab-exclude-source-row")
                    .label(crate::localization::text(
                        "lance.search_lab.exclude_source_row_checkbox",
                    ))
                    .checked(self.query_draft.exclude_source_row)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.query_draft.exclude_source_row = *checked;
                        cx.notify();
                    })),
            ));
        }
        let fts_blocked = mode.uses_fts_field() && self.draft.full_text_fields.is_empty();
        row = row.child(beside_inputs(
            Button::new("search-lab-add-query")
                .disabled_edged(fts_blocked)
                .label(crate::localization::text(
                    "lance.search_lab.add_query_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.add_query(cx))),
        ));
        let import_button = self.render_query_import_button(cx);
        row = row.child(beside_inputs(import_button));
        let fts_status = mode.uses_fts_field().then(|| match &self.full_text_status {
            FullTextFieldStatus::Loading => dim_note(crate::localization::text(
                "lance.search_lab.fts_fields_loading",
            )),
            FullTextFieldStatus::Failed(error) => dim_note(crate::localization::format(
                "lance.search_lab.fts_fields_failed",
                &[("error", &error.display_text())],
            )),
            FullTextFieldStatus::Loaded if self.draft.full_text_fields.is_empty() => dim_note(
                crate::localization::text("lance.search_lab.fts_fields_none"),
            ),
            FullTextFieldStatus::Loaded => div().into_any_element(),
        });
        panel_box()
            .child(panel_title("lance.search_lab.add_query_title"))
            .child(row)
            .children(fts_status)
            .child(dim_note(crate::localization::text(match mode {
                // Raw vector queries only arrive by import; the selector
                // never shows that mode.
                LabQueryMode::TextToVector | LabQueryMode::RawVector => {
                    "lance.search_lab.query_mode_text_note"
                }
                LabQueryMode::SimilarToRow => "lance.search_lab.query_mode_row_note",
                LabQueryMode::FullText => "lance.search_lab.query_mode_full_text_note",
                LabQueryMode::Hybrid => "lance.search_lab.query_mode_hybrid_note",
            })))
            .children(self.render_query_import_status())
            .child(
                control_row()
                    .child(field(
                        "lance.search_lab.suite_queries_label",
                        Select::new(&self.inputs.setup_query_select)
                            .w(px(Theme::scaled(220.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-remove-query")
                            .disabled_edged(
                                self.setup_query.is_none() || self.draft.suite.queries.len() <= 1,
                            )
                            .label(crate::localization::text(
                                "lance.search_lab.remove_query_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.remove_setup_query(cx))),
                    )),
            )
            .into_any_element()
    }

    pub(super) fn render_embedder_inputs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        panel_box()
            .child(panel_title("lance.search_lab.embedder_title"))
            .children(embedder_panel(
                &self.inputs.embedder_select,
                &self.inputs.embedder_model_input,
                &self.embedder_draft,
                self.draft.frozen_query_model(),
                self.draft.requires_embedder(),
                "search-lab-network-opt-in",
                cx.listener(|this, checked: &bool, _, cx| {
                    this.embedder_draft.network_opt_in = *checked;
                    cx.notify();
                }),
            ))
            .into_any_element()
    }

    pub(super) fn render_budget_inputs(&self) -> AnyElement {
        panel_box()
            .child(panel_title("lance.search_lab.budgets_title"))
            .child(
                control_row()
                    .child(field(
                        "lance.search_lab.latency_budget_label",
                        Input::new(&self.inputs.latency_budget_input)
                            .w(px(Theme::scaled(130.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search_lab.cost_budget_label",
                        Input::new(&self.inputs.cost_budget_input)
                            .w(px(Theme::scaled(130.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search_lab.budget_currency_label",
                        Input::new(&self.inputs.budget_currency_input)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    )),
            )
            .child(dim_note(crate::localization::text(
                "lance.search_lab.budgets_note",
            )))
            .into_any_element()
    }
}
