//! Search Lab header, tabs, toolbar, setup and status.

use super::*;
use crate::lance::retrieval_backend::query_display_name;
use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::WholePointSize as _;
use crate::lance::view_support::{
    beside_inputs, cancel_button, disabled_because, primary_row_button, sub_tab_bar,
};

impl SearchLabView {
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.syncing_controls = true;
        if let Some(lane) = self.draft.lanes.get(self.selected_lane) {
            let top_k = lane
                .configs()
                .values()
                .next()
                .map(|config| config.top_k)
                .unwrap_or(1);
            let execution = lane
                .configs()
                .values()
                .next()
                .map(|config| config.execution)
                .unwrap_or(ExecutionMode::Exact);
            let metric = lane
                .configs()
                .values()
                .next()
                .and_then(|config| config.metric)
                .unwrap_or(VectorMetric::Euclidean);
            self.lane_top_k_input.update(cx, |input, cx| {
                input.set_value(top_k.to_string(), window, cx);
            });
            self.lane_execution_select.update(cx, |select, cx| {
                select.set_selected_index(
                    Some(IndexPath::new(match execution {
                        ExecutionMode::Exact => 0,
                        ExecutionMode::Approximate => 1,
                    })),
                    window,
                    cx,
                );
            });
            self.lane_metric_select.update(cx, |select, cx| {
                select.set_selected_index(
                    Some(IndexPath::new(match metric {
                        VectorMetric::Euclidean => 0,
                        VectorMetric::Cosine => 1,
                        VectorMetric::DotProduct => 2,
                        VectorMetric::Hamming => 3,
                    })),
                    window,
                    cx,
                );
            });
            self.lane_warm_select.update(cx, |select, cx| {
                select.set_selected_index(
                    Some(IndexPath::new(match lane.execution().warm_state {
                        WarmState::Cold | WarmState::Unknown => 0,
                        WarmState::Warm => 1,
                    })),
                    window,
                    cx,
                );
            });
            if let Some(settings) = self.draft.lane_hybrid_settings(self.selected_lane) {
                self.lane_hybrid.sync_from(&settings, window, cx);
            }
        }
        let own = self.draft.resolved_dataset.version;
        let version_options = self.lane_version_options();
        let lane_version = self
            .draft
            .lane_version(self.selected_lane)
            .filter(|version| *version != own);
        let version_index = version_options
            .iter()
            .position(|option| *option == lane_version);
        let version_labels: Vec<String> = version_options
            .iter()
            .map(|option| lane_version_label(*option, own, &self.version_tags))
            .collect();
        self.lane_version_select.update(cx, |select, cx| {
            select.set_items(version_labels, window, cx);
            select.set_selected_index(version_index.map(IndexPath::new), window, cx);
        });
        let history = self.history.labels();
        let history_index = self.history.selected_index();
        self.history_select.update(cx, |select, cx| {
            select.set_items(history, window, cx);
            select.set_selected_index(history_index.map(IndexPath::new), window, cx);
        });
        let candidates = self.candidate_ids();
        let candidate_index = self
            .selected_candidate
            .as_ref()
            .and_then(|selected| candidates.iter().position(|id| id == selected));
        let candidate_labels: Vec<String> =
            candidates.iter().map(|id| lane_display_name(id)).collect();
        self.candidate_select.update(cx, |select, cx| {
            select.set_items(candidate_labels, window, cx);
            select.set_selected_index(candidate_index.map(IndexPath::new), window, cx);
        });
        let queries = self.result_query_ids();
        let query_index = self
            .selected_query
            .as_ref()
            .and_then(|selected| queries.iter().position(|id| id == selected));
        let query_labels = queries.iter().map(|id| query_display_name(id)).collect();
        self.query_select.update(cx, |select, cx| {
            select.set_items(query_labels, window, cx);
            select.set_selected_index(query_index.map(IndexPath::new), window, cx);
        });
        let judgment_index = self
            .draft
            .suite
            .queries
            .iter()
            .position(|query| query.id.as_str() == self.judgment_query);
        let judgment_queries: Vec<String> = self
            .draft
            .suite
            .queries
            .iter()
            .map(|query| query.id.as_str().to_owned())
            .collect();
        let judgment_labels = judgment_queries
            .iter()
            .map(|id| query_display_name(id))
            .collect();
        self.judgment_query_select.update(cx, |select, cx| {
            select.set_items(judgment_labels, window, cx);
            select.set_selected_index(judgment_index.map(IndexPath::new), window, cx);
        });
        self.sync_input_controls(judgment_queries, window, cx);
        self.syncing_controls = false;
        self.controls_dirty = false;
    }

    pub(super) fn render_header(&self, tabs: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .flex_shrink_0()
            .border_b_1()
            .border_color(Theme::border())
            // The baseline follows the latest Search-tab run unless kept.
            .children(self.newer_search_waiting.then(|| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::warning())
                    .child(crate::localization::text(
                        "lance.search_lab.newer_search_waiting",
                    ))
            }))
            .child(
                Checkbox::new("search-lab-keep-baseline")
                    .label(crate::localization::text(
                        "lance.search_lab.keep_baseline_checkbox",
                    ))
                    .checked(self.baseline_pinned)
                    .on_click(cx.listener(|_, checked: &bool, _, cx| {
                        cx.emit(SearchLabEvent::PinBaseline(*checked));
                    })),
            )
            // The breadcrumb already names the tab's version.
            .children(self.distinct_dataset_version().map(|version| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::format(
                        "lance.search_lab.dataset_version",
                        &[("version", &version.to_string())],
                    ))
            }))
            // Only while an export or promotion runs.
            .when(
                self.export_operation.is_active() || self.promote_operation.is_active(),
                |header| {
                    header.child(cancel_button(
                        "search-lab-cancel-secondary",
                        "lance.search_lab.cancel_secondary_button",
                        false,
                        cx.listener(|this, _, _, cx| {
                            this.export_operation.cancel();
                            this.promote_operation.cancel();
                            cx.notify();
                        }),
                    ))
                },
            )
            .child(if self.run_operation.is_active() {
                cancel_button(
                    "search-lab-cancel-run",
                    "lance.search_lab.cancel_run_button",
                    self.run_operation.phase() == OperationPhase::CancelRequested,
                    cx.listener(|this, _, _, cx| {
                        this.run_operation.cancel();
                        cx.notify();
                    }),
                )
            } else {
                primary_row_button(
                    "search-lab-run",
                    "lance.search_lab.run_button",
                    false,
                    cx.listener(|this, _, _, cx| this.run_experiment(cx)),
                )
            })
            // The sub-tabs stand in for the tool's name.
            .map(|controls| crate::lance::view_support::tabbed_header(tabs, controls))
    }

    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        sub_tab_bar(
            "search-lab-section-tabs",
            [
                crate::localization::text("lance.search_lab.setup_tab"),
                crate::localization::text("lance.search_lab.results_tab"),
                crate::localization::text("lance.search_lab.tradeoffs_tab"),
                crate::localization::text("lance.search_lab.judgments_tab"),
            ],
            self.section.index(),
            move |index, _, app| {
                if let Some(section) = LabSection::at(*index) {
                    this.update(app, |this, cx| {
                        this.show_section(section);
                        this.validation = None;
                        cx.notify();
                    });
                }
            },
        )
        .suffix(tab_bar_status(
            self.render_status()
                .into_iter()
                .chain(self.validation.as_ref().map(lab_validation_text))
                .chain(
                    self.judgment_status
                        .map(|key| status_line(key, Theme::text_dim())),
                ),
        ))
        .into_any_element()
    }

    /// The pinned bar over Results and Trade-offs: only the two pickers
    /// that change what the page shows. Export and promote live in their
    /// own section at the end of the page.
    pub(super) fn render_result_toolbar(&mut self, _cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(6.0)))
            .flex_shrink_0()
            .child(field(
                "lance.search_lab.frozen_result_label",
                Select::new(&self.history_select)
                    .w(px(Theme::scaled(210.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.search_lab.candidate_label",
                Select::new(&self.candidate_select)
                    .w(px(Theme::scaled(160.0)))
                    .into_any_element(),
            ))
            .into_any_element()
    }

    /// "Export and promote": the replay bundle, code export and preset
    /// promotion for the selected frozen result, as the last section of
    /// the Results and Trade-offs pages.
    pub(super) fn render_export_and_promote(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let needs_result = self
            .history
            .selected()
            .is_none()
            .then(|| crate::localization::text("lance.search_lab.needs_frozen_result"));
        let anchor = match self.section {
            LabSection::Tradeoffs => self.tradeoffs_promote_anchor.clone(),
            _ => self.results_promote_anchor.clone(),
        };
        div()
            .id("search-lab-export-promote")
            .anchor_scroll(Some(anchor))
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .pt(px(Theme::scaled(8.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(crate::lance::view_support::section_label(
                "lance.search_lab.export_promote_title",
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(beside_inputs(
                        disabled_because(
                            Button::new("search-lab-export-replay"),
                            needs_result.clone(),
                        )
                        .disabled_edged(
                            self.history.selected().is_none() || self.export_operation.is_active(),
                        )
                        .label(crate::localization::text(
                            "lance.search_lab.export_replay_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.export_replay(cx))),
                    ))
                    .child(field(
                        "lance.search_lab.code_language_label",
                        Select::new(&self.export_language_select)
                            .w(px(Theme::scaled(130.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        disabled_because(
                            Button::new("search-lab-export-code"),
                            needs_result.clone(),
                        )
                        .disabled_edged(
                            self.history.selected().is_none() || self.export_operation.is_active(),
                        )
                        .label(crate::localization::text(
                            "lance.search_lab.export_code_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.export_code(cx))),
                    ))
                    .child(beside_inputs(
                        disabled_because(Button::new("search-lab-copy-code"), needs_result.clone())
                            .disabled_edged(self.history.selected().is_none())
                            .label(crate::localization::text(
                                "lance.search_lab.copy_code_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_code(cx))),
                    )),
            )
            .children(self.export_outcome())
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.search_lab.preset_name_label",
                        Input::new(&self.preset_name_input)
                            // Wide enough for the placeholder ("Name for the
                            // promoted preset") without clipping.
                            .w(px(Theme::scaled(230.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        disabled_because(Button::new("search-lab-promote"), needs_result)
                            .disabled_edged(
                                self.history.selected().is_none()
                                    || self.promote_operation.is_active(),
                            )
                            .label(crate::localization::text("lance.search_lab.promote_button"))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.request_promotion(cx);
                                // Focus the lab so Escape reaches it and
                                // closes the question.
                                if this.promote_pending.is_some() {
                                    window.focus(&this.focus_handle, cx);
                                }
                            })),
                    )),
            )
            .children(self.render_promote_confirmation(cx))
            .children(self.promote_outcome())
            .into_any_element()
    }

    /// The question Promote preset asks before it writes: which lanes go
    /// into the preset, under what name, and that nothing is overwritten.
    fn render_promote_confirmation(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let pending = self.pending_promotion(cx)?;
        // A winner that is the run's own baseline keeps every lane (see
        // `winner_spec`), so the question names the whole run.
        let baseline = self
            .history
            .selected()
            .map(|result| result.spec().baseline_lane_id().to_string());
        let winner = pending
            .winner
            .as_ref()
            .filter(|lane| Some(lane.as_str()) != baseline.as_deref());
        let prompt = match winner {
            Some(lane) => {
                let lane_name = lane_display_name(lane);
                crate::localization::format(
                    "lance.search_lab.promote_confirm_winner",
                    &[
                        ("name", pending.name.as_str()),
                        ("lane", lane_name.as_str()),
                    ],
                )
            }
            None => crate::localization::format(
                "lance.search_lab.promote_confirm_experiment",
                &[("name", pending.name.as_str())],
            ),
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(4.0)))
                .p(px(Theme::scaled(8.0)))
                .border_1()
                .border_color(Theme::control_border())
                .rounded(px(Theme::scaled(4.0)))
                .child(
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .child(prompt),
                )
                .child(crate::lance::view_support::note_text(
                    "lance.search_lab.promote_confirm_effect",
                ))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(Theme::scaled(8.0)))
                        .child(primary_row_button(
                            "search-lab-promote-confirm",
                            "lance.search_lab.promote_confirm_button",
                            false,
                            cx.listener(|this, _, _, cx| this.promote_preset(cx)),
                        ))
                        .child(
                            Button::new("search-lab-promote-dismiss")
                                .label(crate::localization::text(
                                    "lance.search_lab.promote_confirm_cancel",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| this.cancel_promotion(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_setup(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        // The lane being edited, as a segmented control rather than a
        // fourth tab row: the Setup/Results sub-tabs above are the last
        // tier. A lane on another version says which, right on its segment.
        let lane_switch = crate::segmented::segmented_control(
            "search-lab-lanes",
            self.draft.lanes.iter().enumerate().map(|(index, lane)| {
                let name = lane_display_name(lane.id());
                let label = match lane.resolved_dataset() {
                    Some(own) => crate::localization::format(
                        "lance.search_lab.lane_tab_with_version",
                        &[("lane", &name), ("version", &own.version.to_string())],
                    ),
                    None => name,
                };
                (index, label)
            }),
            self.selected_lane,
            move |index, _, app| {
                this.update(app, |this, cx| {
                    if index < this.draft.lanes.len() {
                        this.selected_lane = index;
                        this.controls_dirty = true;
                        this.validation = None;
                        cx.notify();
                    }
                });
            },
        );
        let lane_row = crate::lance::view_support::whole_point_segments(lane_switch);
        let controls = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(setup_scope_text(
                        self.draft.suite.queries.len(),
                        self.draft.lanes.len(),
                    )),
            )
            .child(lane_row)
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.search_lab.top_k_label",
                        Input::new(&self.lane_top_k_input)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search_lab.execution_label",
                        Select::new(&self.lane_execution_select)
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search_lab.metric_label",
                        Select::new(&self.lane_metric_select)
                            .w(px(Theme::scaled(130.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search_lab.warm_state_label",
                        Select::new(&self.lane_warm_select)
                            .w(px(Theme::scaled(140.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.search_lab.lane_version_label",
                        // Wide enough for "Lab version (v23 · bad-release)":
                        // the tag is what tells the versions apart.
                        Select::new(&self.lane_version_select)
                            .w(px(Theme::scaled(250.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-add-candidate")
                            .label(crate::localization::text(
                                "lance.search_lab.add_candidate_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.add_candidate(cx))),
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-remove-candidate")
                            .disabled_edged(self.selected_lane == 0 || self.draft.lanes.len() <= 2)
                            .label(crate::localization::text(
                                "lance.search_lab.remove_candidate_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.remove_candidate(cx))),
                    )),
            )
            .children(self.render_lane_hybrid_controls(cx))
            .children(self.render_metric_mismatch(cx))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "lance.search_lab.frozen_scope_note",
                    )),
            )
            .into_any_element();
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(controls)
            .child(self.render_query_inputs(cx))
            .child(self.render_embedder_inputs(cx))
            .child(self.render_budget_inputs())
            .child(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(12.0)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "lance.search_lab.setup_next_action",
                    )),
            )
            .into_any_element()
    }

    /// Per-lane hybrid fusion (RRF vs Linear) and optional RerankerMetadata
    /// controls, shown whenever the selected lane has Hybrid queries so users
    /// can compare RRF vs Linear vs Reranked lanes side-by-side.
    fn render_lane_hybrid_controls(&self, cx: &Context<Self>) -> Option<AnyElement> {
        let settings = self.draft.lane_hybrid_settings(self.selected_lane)?;
        let reranker_enabled = self
            .lane_hybrid
            .reranker_select
            .read(cx)
            .selected_index(cx)
            .is_some_and(|idx| idx.row > 0);
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .child(field(
                "lance.search.hybrid.fusion_strategy_label",
                Select::new(&self.lane_hybrid.fusion_select)
                    .w(px(Theme::scaled(165.0)))
                    .into_any_element(),
            ))
            .child(match settings.fusion_strategy {
                sqlly_retrieval::HybridFusionStrategy::Rrf => field(
                    "lance.search_lab.rank_constant_label",
                    Input::new(&self.lane_hybrid.rank_constant_input)
                        .w(px(Theme::scaled(84.0)))
                        .into_any_element(),
                ),
                sqlly_retrieval::HybridFusionStrategy::Linear => {
                    let vector_pct = (settings.linear_weight * 100.0).round() as u32;
                    let fts_pct = 100u32.saturating_sub(vector_pct);
                    field(
                        "lance.search.hybrid.vector_weight_label",
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(Theme::scaled(6.0)))
                            .child(
                                Input::new(&self.lane_hybrid.linear_weight_input)
                                    .w(px(Theme::scaled(84.0))),
                            )
                            .child(
                                div()
                                    .text_size(px(Theme::font_size_ratio(0.8)))
                                    .text_color(Theme::text_dim())
                                    .child(crate::localization::format(
                                        "lance.search.playground.linear_weight_split",
                                        &[
                                            ("vector_pct", &vector_pct.to_string()),
                                            ("fts_pct", &fts_pct.to_string()),
                                        ],
                                    )),
                            )
                            .into_any_element(),
                    )
                }
            })
            .child(field(
                "lance.search.hybrid.reranker_label",
                Select::new(&self.lane_hybrid.reranker_select)
                    .w(px(Theme::scaled(165.0)))
                    .into_any_element(),
            ));
        if reranker_enabled {
            row = row
                .child(field(
                    "lance.search.hybrid.reranker_model_label",
                    Input::new(&self.lane_hybrid.reranker_model_input)
                        .w(px(Theme::scaled(185.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.hybrid.reranker_endpoint_label",
                    Input::new(&self.lane_hybrid.reranker_endpoint_input)
                        .w(px(Theme::scaled(210.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.search.hybrid.reranker_top_n_label",
                    Input::new(&self.lane_hybrid.reranker_top_n_input)
                        .w(px(Theme::scaled(80.0)))
                        .into_any_element(),
                ));
        }
        Some(row.into_any_element())
    }

    /// The selected lane asks ANN for a metric the column's vector index
    /// was not built for: say so before the run, and offer the index's.
    fn render_metric_mismatch(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let lane = self.draft.lanes.get(self.selected_lane)?;
        let mismatch = search_lab_model::lane_metric_mismatch(lane, &self.vector_index_metrics)?;
        let index_metric = metric_label(mismatch.index_metric);
        Some(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(crate::lance::view_support::warning_text(
                    crate::localization::format(
                        "lance.search_lab.lane_metric_mismatch",
                        &[
                            ("index_metric", index_metric),
                            ("lane_metric", metric_label(mismatch.lane_metric)),
                        ],
                    ),
                ))
                .child(
                    Button::new("search-lab-use-index-metric")
                        .label(crate::localization::format(
                            "lance.search_lab.use_index_metric_button",
                            &[("metric", index_metric)],
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            match this
                                .draft
                                .set_metric(this.selected_lane, mismatch.index_metric)
                            {
                                Ok(()) => this.validation = None,
                                Err(error) => this.validation = Some(error),
                            }
                            this.controls_dirty = true;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_run_operation(&self, cx: &mut Context<Self>) -> AnyElement {
        let phase = self.run_operation.phase();
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .child(crate::localization::text(
                if phase == OperationPhase::Cancelled {
                    "lance.search_lab.run_cancelled"
                } else if phase == OperationPhase::CancelRequested {
                    "lance.search_lab.cancel_requested"
                } else {
                    "lance.search_lab.run_loading"
                },
            ))
            .child(
                Button::new("search-lab-operation")
                    .small_whole()
                    .disabled_edged(phase == OperationPhase::CancelRequested)
                    .label(crate::localization::text(
                        if phase == OperationPhase::Cancelled {
                            "lance.search_lab.retry_button"
                        } else {
                            "lance.search_lab.cancel_run_button"
                        },
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if phase == OperationPhase::Cancelled {
                            this.run_experiment(cx);
                        } else {
                            this.run_operation.cancel();
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }

    /// Announces each finished run, export and promotion once, in the same
    /// words the status line shows. Nothing is final while it still runs.
    fn announce_outcomes(&self) {
        let run = if let Some(error) = &self.run_error {
            Some(crate::localization::format(
                "lance.search_lab.run_failed",
                &[("detail", &error.display_text())],
            ))
        } else if let Some(summary) = self.run_summary {
            // Announced once, wherever the run was started from.
            Some(run_summary_text(summary, LabSection::Setup))
        } else if self.run_operation.phase() == OperationPhase::Cancelled {
            Some(crate::localization::text("lance.search_lab.run_cancelled"))
        } else {
            None
        };
        let export = if let Some(error) = &self.export_error {
            Some(crate::localization::format(
                "lance.search_lab.export_failed",
                &[("detail", &error.display_text())],
            ))
        } else {
            self.export_success.as_ref().map(|success| {
                crate::localization::format(
                    if success.replay {
                        "lance.search_lab.replay_exported"
                    } else {
                        "lance.search_lab.code_exported"
                    },
                    &[("detail", &success.path)],
                )
            })
        };
        let promote = if let Some(error) = &self.promote_error {
            Some(crate::localization::format(
                "lance.search_lab.promote_failed",
                &[("detail", &error.display_text())],
            ))
        } else {
            self.promotion_success.as_ref().map(promoted_text)
        };
        for (slot, operation, outcome) in [
            ("run", &self.run_operation, run),
            ("export", &self.export_operation, export),
            ("promote", &self.promote_operation, promote),
        ] {
            let outcome = outcome.filter(|_| !operation.is_active());
            self.announcer.observe(slot, outcome.as_deref());
        }
    }

    pub(super) fn render_status(&self) -> Vec<AnyElement> {
        self.announce_outcomes();
        let mut output = Vec::new();
        if self.run_operation.is_active() && self.history.selected().is_some() {
            output.push(status_line(
                "lance.search_lab.run_with_frozen_results",
                Theme::info(),
            ));
        }
        if self.run_operation.phase() == OperationPhase::Cancelled {
            output.push(status_line(
                "lance.search_lab.run_cancelled",
                Theme::text_dim(),
            ));
        }
        if let Some(summary) = self.run_summary {
            output.push(run_summary_line(summary, self.section));
        }
        // A lane that failed says why, not just how many runs failed.
        for failures in &self.lane_failures {
            let lane = lane_display_name(&failures.lane_id);
            output.push(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(2.0)))
                    .text_color(Theme::warning())
                    .child(crate::localization::format(
                        "lance.search_lab.lane_failed_reason",
                        &[
                            ("lane", lane.as_str()),
                            ("failed", &crate::localization::count(failures.failed)),
                            ("runs", &crate::localization::count(failures.runs)),
                            ("reason", failures.reason.as_deref().unwrap_or_default()),
                        ],
                    ))
                    .into_any_element(),
            );
        }
        if let Some(error) = &self.run_error {
            output.push(status_detail(
                "lance.search_lab.run_failed",
                &error.display_text(),
                Theme::error(),
            ));
            output.push(status_line(
                "lance.search_lab.run_error_next_action",
                Theme::text_dim(),
            ));
        }
        output
    }

    /// What the last export did, shown right under the export buttons.
    fn export_outcome(&self) -> Option<AnyElement> {
        if self.export_operation.is_active() {
            return Some(inline_outcome(
                crate::localization::text(
                    if self.export_operation.phase() == OperationPhase::CancelRequested {
                        "lance.search_lab.cancel_requested"
                    } else {
                        "lance.search_lab.export_running"
                    },
                ),
                Theme::text_dim(),
            ));
        }
        if let Some(error) = &self.export_error {
            return Some(inline_outcome(
                crate::localization::format(
                    "lance.search_lab.export_failed",
                    &[("detail", &error.display_text())],
                ),
                Theme::error(),
            ));
        }
        self.export_success.as_ref().map(|success| {
            inline_outcome(
                crate::localization::format(
                    if success.replay {
                        "lance.search_lab.replay_exported"
                    } else {
                        "lance.search_lab.code_exported"
                    },
                    &[("detail", &success.path)],
                ),
                Theme::success(),
            )
        })
    }

    /// What the last promotion did (its receipt), shown right under
    /// Promote preset.
    fn promote_outcome(&self) -> Option<AnyElement> {
        if self.promote_operation.is_active() {
            return Some(inline_outcome(
                crate::localization::text(
                    if self.promote_operation.phase() == OperationPhase::CancelRequested {
                        "lance.search_lab.cancel_requested"
                    } else {
                        "lance.search_lab.promote_running"
                    },
                ),
                Theme::text_dim(),
            ));
        }
        if let Some(error) = &self.promote_error {
            return Some(inline_outcome(
                crate::localization::format(
                    "lance.search_lab.promote_failed",
                    &[("detail", &error.display_text())],
                ),
                Theme::error(),
            ));
        }
        self.promotion_success.as_ref().map(|receipt| {
            crate::lance::view_support::receipt_lines(
                promoted_text(receipt),
                [crate::localization::format(
                    "lance.search_lab.promoted_fingerprint",
                    &[("fingerprint", &receipt.fingerprint)],
                )],
            )
            .text_size(px(Theme::font_size_ratio(0.85)))
            .into_any_element()
        })
    }

    pub(super) fn render_empty(&self, key: &'static str) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .items_center()
            .justify_center()
            .px(px(Theme::scaled(16.0)))
            .py(px(Theme::scaled(12.0)))
            .text_color(Theme::text_dim())
            .text_size(px(Theme::font_size_ratio(0.85)))
            .child(crate::localization::text(key))
            .into_any_element()
    }
}

/// The catalog key for the run summary. The success line points at the
/// Results tab, except when Results or Trade-offs (which shows the same
/// run) is already the page on screen.
fn run_summary_key(summary: RunSummary, section: LabSection) -> &'static str {
    match (summary.unsuccessful, section) {
        (0, LabSection::Results | LabSection::Tradeoffs) => "lance.search_lab.run_succeeded_here",
        (0, _) => "lance.search_lab.run_succeeded",
        _ => "lance.search_lab.run_partially_failed",
    }
}

fn run_summary_text(summary: RunSummary, section: LabSection) -> String {
    let runs = summary.runs.to_string();
    match run_summary_key(summary, section) {
        "lance.search_lab.run_succeeded_here" => {
            crate::localization::format("lance.search_lab.run_succeeded_here", &[("runs", &runs)])
        }
        "lance.search_lab.run_succeeded" => {
            crate::localization::format("lance.search_lab.run_succeeded", &[("runs", &runs)])
        }
        _ => crate::localization::format(
            "lance.search_lab.run_partially_failed",
            &[
                ("failed", &crate::localization::count(summary.unsuccessful)),
                ("runs", &runs),
            ],
        ),
    }
}

/// The lane metric select's own words for a metric.
fn metric_label(metric: VectorMetric) -> &'static str {
    match metric {
        VectorMetric::Euclidean => "L2",
        VectorMetric::Cosine => "Cosine",
        VectorMetric::DotProduct => "Dot",
        VectorMetric::Hamming => "Hamming",
    }
}

/// The promotion's success line, as shown and as announced.
fn promoted_text(receipt: &PromotionReceipt) -> String {
    crate::localization::format("lance.search_lab.promoted", &[("name", &receipt.name)])
}

/// An outcome line inside a section, under the action that produced it.
fn inline_outcome(text: String, color: gpui::Hsla) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(color)
        .child(text)
        .into_any_element()
}

fn run_summary_line(summary: RunSummary, section: LabSection) -> AnyElement {
    let text = run_summary_text(summary, section);
    let color = if summary.unsuccessful == 0 {
        Theme::success()
    } else {
        Theme::warning()
    };
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(color)
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_success_line_points_at_results_only_from_tabs_without_the_run() {
        let ok = RunSummary {
            runs: 4,
            unsuccessful: 0,
        };
        for section in [LabSection::Results, LabSection::Tradeoffs] {
            assert_eq!(
                run_summary_key(ok, section),
                "lance.search_lab.run_succeeded_here"
            );
        }
        for section in [LabSection::Setup, LabSection::Judgments] {
            assert_eq!(
                run_summary_key(ok, section),
                "lance.search_lab.run_succeeded"
            );
        }
        let partial = RunSummary {
            runs: 4,
            unsuccessful: 1,
        };
        assert_eq!(
            run_summary_key(partial, LabSection::Results),
            "lance.search_lab.run_partially_failed"
        );
    }
}
