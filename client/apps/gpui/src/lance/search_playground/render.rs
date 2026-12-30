//! Playground controls and the full-text / hybrid result area.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::{
    AnyElement, Context, IntoElement, ParentElement, Render, Styled, Window, div, prelude::*, px,
};
use gpui_component::button::Button;
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use gpui_component::select::Select;
use gpui_component::slider::Slider;
use sqlly_lance::{FilterSemantics, FusionStrategy, SearchExecution};

use super::SearchPlaygroundPanel;
use super::backend::PlaygroundProvenance;
use super::model::*;
use super::saved::{SavedStatus, failure_text};
use crate::lance::theme::Theme;
use crate::lance::view_model::OperationPhase;
use crate::lance::view_support::WholePointSize as _;
use crate::lance::view_support::{
    beside_inputs, disabled_because, disclosure_toggle, error_text, field, note, note_text,
    warning_text,
};

fn row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
}

/// What the actual search did with the filter, from the engine provenance.
pub(crate) fn filter_semantics_key(filter: FilterSemantics) -> Option<&'static str> {
    match filter {
        FilterSemantics::NotRequested => None,
        FilterSemantics::Prefilter => Some("lance.search.playground.result_prefiltered"),
        FilterSemantics::Postfilter => Some("lance.search.playground.result_postfiltered"),
    }
}

fn execution_text(execution: SearchExecution) -> String {
    crate::localization::text(match execution {
        SearchExecution::Exact => "lance.search.playground.component_exact",
        SearchExecution::Ann => "lance.search.playground.component_ann",
        SearchExecution::FullText | SearchExecution::HybridRrf | SearchExecution::Unknown => {
            "lance.search.playground.component_unknown"
        }
    })
}

fn metric_note(choice: &MetricChoice) -> String {
    match &choice.note {
        MetricNote::NotUsed => crate::localization::text("lance.search.playground.metric_not_used"),
        MetricNote::ExactAll => {
            crate::localization::text("lance.search.playground.metric_exact_all")
        }
        MetricNote::BinaryColumn => {
            crate::localization::text("lance.search.playground.metric_binary_column")
        }
        MetricNote::IndexesUnknown => {
            crate::localization::text("lance.search.playground.metric_indexes_unknown")
        }
        MetricNote::NoVectorIndex => {
            crate::localization::text("lance.search.playground.metric_no_vector_index")
        }
        MetricNote::IndexMetric { index, metrics } => crate::localization::format(
            "lance.search.playground.metric_index_only",
            &[
                ("index", index),
                ("metrics", &join_metrics(metrics)),
                ("hidden", &join_metrics(&choice.hidden)),
            ],
        ),
        MetricNote::IndexMetricUnreported { index } => crate::localization::format(
            "lance.search.playground.metric_index_unreported",
            &[("index", index)],
        ),
    }
}

fn join_metrics(metrics: &[sqlly_lance::DistanceMetric]) -> String {
    metrics
        .iter()
        .map(|metric| metric_label(*metric))
        .collect::<Vec<_>>()
        .join(", ")
}

impl SearchPlaygroundPanel {
    /// The query mode, the filter a filtered-vector search requires and,
    /// for text modes, the text query: always shown.
    fn essential_fields(&self) -> Vec<AnyElement> {
        let mode = self.draft.mode;
        let mut fields = vec![field(
            "lance.search.playground.mode_label",
            Select::new(&self.mode_select)
                .w(px(Theme::scaled(190.0)))
                .into_any_element(),
        )];
        if mode == PlaygroundMode::FilteredVector {
            fields.push(self.filter_field());
        }
        if mode.uses_text() {
            fields.push(field(
                "lance.search.playground.text_query_label",
                Input::new(&self.text_input)
                    .w(px(Theme::scaled(280.0)))
                    .into_any_element(),
            ));
        }
        fields
    }

    /// Metric, text field and RRF k: behind the host's Options disclosure.
    fn option_fields(&self) -> Vec<AnyElement> {
        let mode = self.draft.mode;
        let mut fields = Vec::new();
        if mode != PlaygroundMode::FullText {
            fields.push(field(
                "lance.search.distance_metric_label",
                Select::new(&self.metric_select)
                    .w(px(Theme::scaled(200.0)))
                    .into_any_element(),
            ));
        }
        if mode.uses_text() {
            fields.push(field(
                "lance.search.playground.text_column_label",
                Select::new(&self.text_column_select)
                    .w(px(Theme::scaled(180.0)))
                    .disabled(self.full_text_columns.is_empty())
                    .into_any_element(),
            ));
        }
        if mode == PlaygroundMode::Hybrid {
            fields.push(field(
                "lance.search.hybrid.fusion_strategy_label",
                Select::new(&self.fusion_select)
                    .w(px(Theme::scaled(170.0)))
                    .into_any_element(),
            ));
            match self.draft.fusion_strategy {
                PlaygroundFusionStrategy::Rrf => {
                    fields.push(field(
                        "lance.search.playground.rank_constant_label",
                        Input::new(&self.rank_input)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    ));
                }
                PlaygroundFusionStrategy::Linear => {
                    let split = self
                        .draft
                        .weight_split_percentages()
                        .map(|(vec_pct, fts_pct)| {
                            note(crate::localization::format(
                                "lance.search.playground.linear_weight_split",
                                &[
                                    ("vector_pct", &vec_pct.to_string()),
                                    ("fts_pct", &fts_pct.to_string()),
                                ],
                            ))
                        });
                    fields.push(field(
                        "lance.search.hybrid.vector_weight_label",
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(px(Theme::scaled(8.0)))
                            .child(
                                div()
                                    .w(px(Theme::scaled(120.0)))
                                    .child(Slider::new(&self.vector_weight_slider)),
                            )
                            .child(Input::new(&self.vector_weight_input).w(px(Theme::scaled(76.0))))
                            .children(split)
                            .into_any_element(),
                    ));
                }
            }
            fields.push(field(
                "lance.search.hybrid.reranker_label",
                Select::new(&self.reranker_select)
                    .w(px(Theme::scaled(175.0)))
                    .into_any_element(),
            ));
            if self.draft.reranker_provider != PlaygroundRerankerProvider::None {
                fields.push(field(
                    "lance.search.hybrid.reranker_model_label",
                    Input::new(&self.reranker_model_input)
                        .w(px(Theme::scaled(190.0)))
                        .into_any_element(),
                ));
                fields.push(field(
                    "lance.search.hybrid.reranker_endpoint_label",
                    Input::new(&self.reranker_endpoint_input)
                        .w(px(Theme::scaled(220.0)))
                        .into_any_element(),
                ));
                fields.push(field(
                    "lance.search.hybrid.reranker_top_n_label",
                    Input::new(&self.reranker_top_n_input)
                        .w(px(Theme::scaled(84.0)))
                        .into_any_element(),
                ));
                fields.push(field(
                    "lance.search.hybrid.reranker_api_key_label",
                    Input::new(&self.reranker_api_key_input)
                        .mask_toggle()
                        .w(px(Theme::scaled(180.0)))
                        .into_any_element(),
                ));
            }
        }
        fields
    }

    fn filter_field(&self) -> AnyElement {
        field(
            "lance.search.playground.filter_label",
            Input::new(&self.filter_input)
                .w(px(Theme::scaled(360.0)))
                .into_any_element(),
        )
    }

    /// The filter (unless the mode requires one, which puts it up front)
    /// and its stage: behind the host's Options disclosure.
    fn filter_option_fields(&self) -> Vec<AnyElement> {
        let mode = self.draft.mode;
        if !mode.uses_filter() {
            return Vec::new();
        }
        let mut fields = Vec::new();
        if mode != PlaygroundMode::FilteredVector {
            fields.push(self.filter_field());
        }
        fields.push(field(
            "lance.search.playground.stage_label",
            Select::new(&self.stage_select)
                .w(px(Theme::scaled(150.0)))
                .into_any_element(),
        ));
        fields
    }

    /// How the chosen mode, metric and filter stage behave: kept behind
    /// the "About this search" disclosure so the results stay in view.
    fn about_notes(&self) -> Vec<AnyElement> {
        let mode = self.draft.mode;
        let mut notes = vec![note(metric_note(&self.metric_choice))];
        if mode.uses_filter() {
            notes.push(note_text(stage_semantics_key(self.draft.stage)));
        }
        if mode.uses_text() && !self.full_text_columns.is_empty() {
            notes.push(note_text("lance.search.playground.fts_syntax_hint"));
        }
        if mode == PlaygroundMode::Hybrid {
            notes.push(note_text("lance.search.playground.hybrid_explanation"));
        }
        notes
    }

    /// The disclosure toggle, and the explanations under it when open.
    fn render_about(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(disclosure_toggle(
                "lance-search-about",
                "lance.search.playground.about_toggle",
                self.about_open,
                cx.listener(|this, _, _, cx| this.toggle_about(cx)),
            ))
            .children(
                self.about_open
                    .then(|| self.about_notes())
                    .into_iter()
                    .flatten(),
            )
            .into_any_element()
    }

    /// Notes that must stay visible: a missing index, a pinned version,
    /// missing inputs and validation errors.
    fn render_notes(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let mut notes = Vec::new();
        if self.draft.mode.uses_text() && self.full_text_columns.is_empty() {
            notes.push(warning_text(crate::localization::text(
                "lance.search.playground.no_fts_index",
            )));
        }
        if let Some(version) = self.pinned_version {
            notes.push(
                row()
                    .child(note(crate::localization::format(
                        "lance.search.playground.pinned_version_note",
                        &[("version", &version.to_string())],
                    )))
                    .child(
                        Button::new("lance-playground-unpin")
                            .xsmall_whole()
                            .label(crate::localization::text(
                                "lance.search.playground.unpin_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.clear_pin(cx))),
                    )
                    .into_any_element(),
            );
        }
        if self.inputs_missing {
            notes.push(warning_text(crate::localization::text(
                "lance.search.playground.inputs_missing",
            )));
        }
        if let Some(error) = self.validation {
            notes.push(error_text(crate::localization::text(error.message_key())));
        }
        notes
    }

    fn render_saved(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let has_selection = self.saved.selected().is_some();
        let selected_pinned = self
            .saved
            .selected()
            .is_some_and(|search| search.pinned_version.is_some());
        let delete_label = if self.saved.confirm_delete {
            "lance.search.playground.saved_confirm_delete_button"
        } else {
            "lance.search.playground.saved_delete_button"
        };
        let list = if self.saved.list.is_empty() {
            note_text(if self.saved.loading {
                "lance.search.playground.saved_loading"
            } else {
                "lance.search.playground.saved_empty"
            })
        } else {
            row()
                .child(field(
                    "lance.search.playground.saved_list_label",
                    Select::new(&self.saved.select)
                        .w(px(Theme::scaled(240.0)))
                        .into_any_element(),
                ))
                .child(beside_inputs(
                    disabled_because(
                        Button::new("lance-saved-search-run-pinned"),
                        (has_selection && !selected_pinned).then(|| {
                            crate::localization::text(
                                "lance.search.playground.saved_run_pinned_unavailable",
                            )
                        }),
                    )
                    .disabled_why(reason(
                        !selected_pinned,
                        "lance.disabled_reason.saved_no_pinned",
                    ))
                    .label(crate::localization::text(
                        "lance.search.playground.saved_run_pinned_button",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_selected(RerunVersion::Pinned, window, cx)
                    })),
                ))
                .child(beside_inputs(
                    Button::new("lance-saved-search-run-current")
                        .disabled_why(reason(!has_selection, "lance.disabled_reason.saved_select"))
                        .label(crate::localization::text(
                            "lance.search.playground.saved_run_current_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_selected(RerunVersion::Current, window, cx)
                        })),
                ))
                .child(beside_inputs(
                    Button::new("lance-saved-search-rename")
                        .disabled_why(reason(!has_selection, "lance.disabled_reason.saved_select"))
                        .label(crate::localization::text(
                            "lance.search.playground.saved_rename_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.rename_selected(cx))),
                ))
                .child(beside_inputs(
                    Button::new("lance-saved-search-delete")
                        .disabled_why(reason(!has_selection, "lance.disabled_reason.saved_select"))
                        .label(crate::localization::text(delete_label))
                        .on_click(cx.listener(|this, _, _, cx| this.delete_selected(cx))),
                ))
                .into_any_element()
        };
        let status = self.saved.status.as_ref().map(|status| match status {
            SavedStatus::Saved(name) => note(crate::localization::format(
                "lance.search.playground.saved_status_saved",
                &[("name", name)],
            )),
            SavedStatus::Renamed(name) => note(crate::localization::format(
                "lance.search.playground.saved_status_renamed",
                &[("name", name)],
            )),
            SavedStatus::Deleted(name) => note(crate::localization::format(
                "lance.search.playground.saved_status_deleted",
                &[("name", name)],
            )),
            SavedStatus::Opened {
                name,
                version: Some(version),
            } => note(crate::localization::format(
                "lance.search.playground.saved_status_opened_pinned",
                &[("name", name), ("version", &version.to_string())],
            )),
            SavedStatus::Opened {
                name,
                version: None,
            } => note(crate::localization::format(
                "lance.search.playground.saved_status_opened_current",
                &[("name", name)],
            )),
            SavedStatus::Failed(failure) => error_text(failure_text(failure)),
        });
        let unreadable = (self.saved.unreadable > 0).then(|| {
            warning_text(crate::localization::format(
                "lance.search.playground.saved_unreadable",
                &[("count", &crate::localization::count(self.saved.unreadable))],
            ))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .pt(px(Theme::scaled(4.0)))
            .border_t_1()
            .border_color(Theme::border())
            .child(
                row()
                    .child(field(
                        "lance.search.playground.saved_name_label",
                        Input::new(&self.saved.name_input)
                            .w(px(Theme::scaled(220.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Checkbox::new("lance-saved-search-dont-store-inputs")
                            .label(crate::localization::text(
                                "lance.search.playground.saved_dont_store_inputs",
                            ))
                            .checked(self.saved.dont_store_inputs)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.toggle_dont_store_inputs(*checked, cx)
                            })),
                    ))
                    .child(beside_inputs(
                        Button::new("lance-saved-search-save")
                            .label(crate::localization::text(
                                "lance.search.playground.saved_save_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.save_search(cx))),
                    )),
            )
            .child(list)
            .children(status)
            .children(unreadable)
            .into_any_element()
    }

    /// The full-text or hybrid result area the table view shows in place of
    /// its vector result grid.
    pub fn results_element(&self) -> AnyElement {
        let container = div().flex().flex_col().flex_1().min_h_0();
        if let Some(error) = &self.error {
            return container
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(8.0)))
                .child(error_text(error.display_text()))
                .into_any_element();
        }
        match self.operation.phase() {
            OperationPhase::Running => {
                return container
                    .child(crate::lance::view_support::status_line(
                        "lance.search.playground.running",
                        Theme::text_dim(),
                    ))
                    .into_any_element();
            }
            OperationPhase::CancelRequested => {
                return container
                    .child(crate::lance::view_support::status_line(
                        "lance.search.playground.cancel_requested",
                        Theme::text_dim(),
                    ))
                    .into_any_element();
            }
            OperationPhase::Cancelled => {
                return container
                    .child(crate::lance::view_support::status_line(
                        "lance.search.playground.cancelled",
                        Theme::text_dim(),
                    ))
                    .into_any_element();
            }
            _ => {}
        }
        let Some(rows) = &self.rows else {
            return container
                .child(crate::lance::view_support::status_line(
                    "lance.search.playground.results_empty",
                    Theme::text_dim(),
                ))
                .into_any_element();
        };
        let best = self.context.as_ref().and_then(|context| {
            best_match(&rows.table.columns, &rows.table.rows, &context.id_column)
        });
        let verdict = crate::lance::view_support::verdict_line(
            search_verdict_text(
                rows.table.rows.len(),
                rows.elapsed_ms,
                rows.table.resolved_version,
                self.context
                    .as_ref()
                    .and_then(|context| context.resolved_version),
                best.as_ref(),
            ),
            crate::lance::view_support::VerdictTone::Neutral,
        );
        let mut lines: Vec<String> = Vec::new();
        let mut detail = Vec::new();
        let filter = match &rows.provenance {
            PlaygroundProvenance::FullText(provenance) => {
                detail.push(crate::localization::format(
                    "lance.search.playground.result_full_text",
                    &[
                        ("index", &provenance.index.name),
                        ("index_type", &provenance.index.index_type),
                        ("column", &provenance.index.column),
                        ("score_column", &provenance.score.column),
                    ],
                ));
                provenance.filter
            }
            PlaygroundProvenance::Hybrid(provenance) => {
                match provenance.fusion.strategy {
                    FusionStrategy::Rrf { .. } => {
                        detail.push(crate::localization::format(
                            "lance.search.playground.result_hybrid",
                            &[
                                (
                                    "rank_constant",
                                    &provenance.fusion.rank_constant.to_string(),
                                ),
                                ("score_column", &provenance.fusion.score_column),
                                (
                                    "vector_execution",
                                    &execution_text(provenance.vector_execution),
                                ),
                                ("index", &provenance.full_text_index.name),
                                ("column", &provenance.full_text_index.column),
                            ],
                        ));
                    }
                    FusionStrategy::Linear { vector_weight } => {
                        let vector_pct = (vector_weight * 100.0).round() as u32;
                        let fts_pct = 100u32.saturating_sub(vector_pct);
                        detail.push(crate::localization::format(
                            "lance.search.playground.result_hybrid_linear",
                            &[
                                ("vector_pct", &vector_pct.to_string()),
                                ("fts_pct", &fts_pct.to_string()),
                                ("score_column", &provenance.fusion.score_column),
                                (
                                    "vector_execution",
                                    &execution_text(provenance.vector_execution),
                                ),
                                ("index", &provenance.full_text_index.name),
                                ("column", &provenance.full_text_index.column),
                            ],
                        ));
                    }
                }
                if provenance.fusion.reranked {
                    let model = rows.reranker_model.as_deref().unwrap_or("");
                    detail.push(crate::localization::format(
                        "lance.search.playground.result_reranked",
                        &[("model", model)],
                    ));
                }
                detail.push(crate::localization::format(
                    "lance.search.playground.result_components",
                    &[
                        ("vector_rank", &provenance.fusion.vector_rank_column),
                        ("text_rank", &provenance.fusion.full_text_rank_column),
                        ("vector_score", &provenance.fusion.vector_score_column),
                        ("text_score", &provenance.fusion.full_text_score_column),
                    ],
                ));
                provenance.filter
            }
        };
        detail.extend(filter_semantics_key(filter).map(crate::localization::text));
        if self.about_open {
            lines.extend(detail);
        }
        let lines_empty = lines.is_empty();
        let summary = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(4.0)))
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .children(lines);
        let body = match &self.grid {
            Some(grid) => div()
                .flex_1()
                .min_h_0()
                .child(crate::lance::view_support::filling_grid(grid))
                .into_any_element(),
            None => crate::lance::view_support::status_line(
                "lance.search.playground.no_rows",
                Theme::text_dim(),
            ),
        };
        container
            .child(crate::lance::view_support::verdict_inset(verdict))
            .when(!lines_empty, |container| container.child(summary))
            .child(body)
            .into_any_element()
    }
}

impl SearchPlaygroundPanel {
    /// The panel in two parts, so the host can put its Run row between
    /// them: the mode, filter and notes the run depends on, then the
    /// "About this search" disclosure and saved searches.
    pub fn render_parts(&mut self, window: &mut Window, cx: &mut Context<Self>) -> PlaygroundParts {
        self.sync_saved_select(window, cx);
        self.sync_mode_select(window, cx);
        let lower = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(self.render_about(cx))
            .child(self.render_saved(cx))
            .into_any_element();
        PlaygroundParts {
            essentials: self.essential_fields(),
            options: self.option_fields(),
            filter_options: self.filter_option_fields(),
            notes: self.render_notes(cx),
            lower,
        }
    }
}

/// The panel's controls in pieces, so the table view can put its own
/// fields, the Options disclosure and its Run row between them.
pub struct PlaygroundParts {
    /// Query mode, a required filter and, for text modes, the text query.
    pub essentials: Vec<AnyElement>,
    /// Metric, text field and RRF k, for the Options disclosure.
    pub options: Vec<AnyElement>,
    /// The optional filter and its stage, for the Options disclosure.
    pub filter_options: Vec<AnyElement>,
    /// Notes that stay visible: a missing index, a pinned version, missing
    /// inputs and validation errors.
    pub notes: Vec<AnyElement>,
    /// "About this search" and the saved searches, after the Run row.
    pub lower: AnyElement,
}

impl Render for SearchPlaygroundPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let parts = self.render_parts(window, cx);
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(row().children(parts.essentials).children(parts.options))
            .child(row().children(parts.filter_options))
            .children(parts.notes)
            .child(parts.lower)
    }
}

impl SearchPlaygroundPanel {
    /// `true` while cancellation of a playground search is pending.
    pub fn cancel_requested(&self) -> bool {
        self.operation.phase() == OperationPhase::CancelRequested
    }
}
