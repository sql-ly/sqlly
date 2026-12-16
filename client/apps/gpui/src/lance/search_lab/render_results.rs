//! Query, ranking, metric and judgment result tabs.

use super::lab_verdict::{lab_verdict, lab_verdict_inputs};
use super::slope_chart::{
    chart_height, legend_text_color, paint_slope_chart, slope_lines, trend_colors,
};
use super::*;
use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::{
    beside_inputs, natural_width, sized_grid_pane, verdict_line, verdict_line_keyed,
};

impl SearchLabView {
    /// Metrics, per-query rows and the selected query's ranking movement
    /// on one page, under the verdict sentence.
    pub(super) fn render_results(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let toolbar = self.render_result_toolbar(cx);
        if self.history.selected().is_none() {
            // The pinned verdict already says to run an experiment; the
            // page under it stays empty rather than repeating that.
            let running = self
                .run_operation
                .is_active()
                .then(|| self.render_run_operation(cx));
            return div()
                .flex()
                .flex_col()
                .flex_1()
                .min_h_0()
                .child(toolbar)
                .child(self.render_pinned_verdict())
                .children(running)
                .into_any_element();
        }
        let metrics = sized_grid_pane(
            "lance.search_lab.metrics_tab",
            self.metric_grid.as_ref(),
            "lance.search_lab.metrics_empty",
            320.0,
            cx,
        );
        let queries = sized_grid_pane(
            "lance.search_lab.queries_tab",
            self.query_grid.as_ref(),
            "lance.search_lab.query_rows_empty",
            260.0,
            cx,
        );
        let deltas = self.render_query_deltas(cx);
        let ranking = self.render_ranking_part(cx);
        let export = self.render_export_and_promote(cx);
        // The pickers and the verdict stay put; everything below scrolls.
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(toolbar)
            .child(self.render_pinned_verdict())
            .child(
                div()
                    .id("search-lab-results-scroll")
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.results_scroll)
                    .gap(px(Theme::scaled(8.0)))
                    .pt(px(Theme::scaled(8.0)))
                    .pb(px(Theme::scaled(12.0)))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(Theme::scaled(2.0)))
                            .px(px(Theme::scaled(12.0)))
                            .child(metrics)
                            .child(crate::lance::view_support::note_text(
                                "lance.search_lab.metrics_note",
                            )),
                    )
                    .child(deltas)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(Theme::scaled(4.0)))
                            .px(px(Theme::scaled(12.0)))
                            .child(queries)
                            .child(natural_width(
                                Button::new("search-lab-inspect-query")
                                    .disabled_edged(self.query_grid.is_none())
                                    .label(crate::localization::text(
                                        "lance.search_lab.inspect_query_button",
                                    ))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.show_selected_query_ranking(cx)
                                    })),
                            )),
                    )
                    .child(ranking)
                    .child(export),
            )
            .into_any_element()
    }

    /// The verdict under the pickers, above the scroll area, ruled off
    /// from the page that scrolls beneath it.
    fn render_pinned_verdict(&self) -> AnyElement {
        div()
            .flex_shrink_0()
            .pb(px(Theme::scaled(6.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(self.render_lab_verdict())
            .into_any_element()
    }

    /// The verdict sentence for the selected run and candidate.
    fn render_lab_verdict(&self) -> AnyElement {
        let inputs = self.history.selected().and_then(|result| {
            let candidate = self.selected_candidate.as_deref()?;
            lab_verdict_inputs(result, candidate, &self.metric_rows)
        });
        let verdict = lab_verdict(inputs.as_ref());
        crate::lance::view_support::verdict_inset(match verdict.key {
            Some(key) => verdict_line_keyed(key, verdict.rest, verdict.tone),
            None => verdict_line(verdict.rest, verdict.tone),
        })
    }

    /// The selected query's ranking: the query picker and judge action
    /// with the relevance legend beside them, how each lane scored, the
    /// slope chart, and the movement grid as evidence.
    fn render_ranking_part(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let (lines, deepest) = slope_lines(&self.rank_rows);
        let chart = (!lines.is_empty()).then(|| {
            let height = chart_height(&lines, deepest);
            div()
                .h(px(height))
                .w_full()
                .child(
                    gpui::canvas(
                        |_, _, _| (),
                        move |bounds, (), window, cx| {
                            paint_slope_chart(bounds, &lines, deepest, window, cx)
                        },
                    )
                    .size_full(),
                )
                .into_any_element()
        });
        let legend = chart.is_some().then(slope_legend);
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(div().px(px(Theme::scaled(12.0))).child(
                crate::lance::view_support::section_label("lance.search_lab.ranking_tab"),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .px(px(Theme::scaled(12.0)))
                    .child(field(
                        "lance.search_lab.query_label",
                        Select::new(&self.query_select)
                            .w(px(Theme::scaled(220.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("search-lab-judge-selected-hit")
                            .disabled_edged(self.rank_grid.is_none())
                            .label(crate::localization::text(
                                "lance.search_lab.judge_hit_button",
                            ))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.use_selected_hit_for_judgment(window, cx)
                            })),
                    ))
                    .child(beside_inputs(relevance_legend())),
            )
            .children(self.render_query_vector_sources())
            .children(self.render_query_score_notes())
            .children(chart.map(|chart| div().px(px(Theme::scaled(12.0))).child(chart)))
            .children(legend)
            .child(div().px(px(Theme::scaled(12.0))).child(sized_grid_pane(
                "lance.search_lab.movement_label",
                self.rank_grid.as_ref(),
                "lance.search_lab.ranking_empty",
                320.0,
                cx,
            )))
            .into_any_element()
    }

    /// How each lane turned the selected text or row query into a vector,
    /// as the runner measured it. Raw-vector queries have no such evidence.
    fn render_query_vector_sources(&self) -> Vec<AnyElement> {
        let (Some(result), Some(query)) = (self.history.selected(), self.selected_query.as_deref())
        else {
            return Vec::new();
        };
        let lanes = [
            Some(result.spec().baseline_lane_id().to_owned()),
            self.selected_candidate.clone(),
        ];
        lanes
            .into_iter()
            .flatten()
            .filter_map(|lane| {
                let evidence = lab_inputs_model::query_vector_source(result, &lane, query)?;
                let text = crate::lance::view_support::readable_inline(evidence);
                let lane_name = lane_display_name(&lane);
                Some(
                    div()
                        .px(px(Theme::scaled(12.0)))
                        .py(px(Theme::scaled(2.0)))
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::format(
                            "lance.search_lab.vector_source",
                            &[("lane", &lane_name), ("evidence", &text)],
                        ))
                        .into_any_element(),
                )
            })
            .collect()
    }

    /// How to read each lane's scores for the selected full-text or hybrid
    /// query: native BM25, or SQLLY-derived RRF with component ranks only
    /// where the runner measured them.
    fn render_query_score_notes(&self) -> Vec<AnyElement> {
        let (Some(result), Some(query)) = (self.history.selected(), self.selected_query.as_deref())
        else {
            return Vec::new();
        };
        let lanes = [
            Some(result.spec().baseline_lane_id().to_owned()),
            self.selected_candidate.clone(),
        ];
        lanes
            .into_iter()
            .flatten()
            .filter_map(|lane| {
                let note = lab_inputs_model::lane_score_note(result, &lane, query)?;
                let lane_name = lane_display_name(&lane);
                Some(
                    div()
                        .px(px(Theme::scaled(12.0)))
                        .py(px(Theme::scaled(2.0)))
                        .text_size(px(Theme::font_size_ratio(0.8)))
                        .text_color(Theme::text_dim())
                        .child(lane_score_note_text(&lane_name, &note))
                        .into_any_element(),
                )
            })
            .collect()
    }

    pub(super) fn render_judgments(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let controls = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(field(
                "lance.search_lab.judgment_query_label",
                Select::new(&self.judgment_query_select)
                    .w(px(Theme::scaled(210.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.search_lab.judgment_record_label",
                Input::new(&self.judgment_record_input)
                    .w(px(Theme::scaled(190.0)))
                    .into_any_element(),
            ))
            .child(field(
                "lance.search_lab.judgment_grade_label",
                Select::new(&self.judgment_grade_select)
                    .w(px(Theme::scaled(180.0)))
                    .into_any_element(),
            ))
            .child(beside_inputs(relevance_legend()))
            .child(beside_inputs(
                crate::lance::view_support::primary_row_button(
                    "search-lab-save-judgment",
                    "lance.search_lab.save_judgment_button",
                    false,
                    cx.listener(|this, _, _, cx| this.save_judgment(cx)),
                ),
            ))
            .child(beside_inputs(
                Button::new("search-lab-use-selected-judgment")
                    .label(crate::localization::text(
                        "lance.search_lab.use_judgment_button",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        let selected = this
                            .judgment_grid
                            .as_ref()
                            .and_then(|grid| selected_source_row(grid, cx))
                            .and_then(|row| judgment_row(&this.draft, row))
                            .map(|(query, record)| (query.to_owned(), record.to_owned()));
                        if let Some((query, record)) = selected {
                            this.judgment_query = query;
                            this.judgment_record_input.update(cx, |input, cx| {
                                input.set_value(record, window, cx);
                            });
                            this.controls_dirty = true;
                            cx.notify();
                        }
                    })),
            ))
            .into_any_element();
        let body = if self
            .draft
            .suite
            .queries
            .iter()
            .all(|query| query.judgments.is_empty())
        {
            self.render_empty("lance.search_lab.judgments_empty")
        } else if let Some(grid) = &self.judgment_grid {
            div()
                .flex_1()
                .min_h_0()
                .child(grid.clone())
                .into_any_element()
        } else {
            self.render_empty("lance.search_lab.judgments_empty")
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(controls)
            .child(self.render_suite_import(cx))
            .child(body)
            .into_any_element()
    }
}

/// The relevance grades, shown as a legend beside the judging controls
/// rather than a caption: what each number in the Relevance column means.
pub(super) fn relevance_legend() -> AnyElement {
    let item = |grade: &str, key: &'static str| {
        div()
            .flex()
            .flex_row()
            .items_baseline()
            .gap(px(Theme::scaled(3.0)))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(grade.to_string()),
            )
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(key)),
            )
    };
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(10.0)))
        .px(px(Theme::scaled(8.0)))
        .py(px(Theme::scaled(3.0)))
        .rounded(px(Theme::scaled(4.0)))
        .border_1()
        .border_color(Theme::border())
        .text_size(px(Theme::font_size_ratio(0.85)))
        .child(
            div()
                .text_color(Theme::text_dim())
                .child(crate::localization::text("lance.search_lab.legend_title")),
        )
        .child(item("0", "lance.search_lab.legend_not_relevant"))
        .child(item("1", "lance.search_lab.legend_slightly"))
        .child(item("2", "lance.search_lab.legend_relevant"))
        .child(item("3", "lance.search_lab.legend_highly"))
        .child(item("–", "lance.search_lab.legend_unjudged"))
        .into_any_element()
}

/// The slope chart's key: what ▲ and ▼ (and the dashed line) mean, each in
/// its trend colour, so the direction never rests on colour alone.
fn slope_legend() -> AnyElement {
    let (up, down) = trend_colors();
    // The key is text: 4.5:1 on the canvas and on a panel behind it.
    let ink = |c| legend_text_color(legend_text_color(c, Theme::bg()), Theme::panel_bg());
    let (up, down) = (ink(up), ink(down));
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .gap(px(Theme::scaled(16.0)))
        .px(px(Theme::scaled(12.0)))
        .text_size(px(Theme::font_size_ratio(0.8)))
        .child(div().text_color(up).child(crate::localization::text(
            "lance.search_lab.slope_legend_up",
        )))
        .child(div().text_color(down).child(crate::localization::text(
            "lance.search_lab.slope_legend_down",
        )))
        .into_any_element()
}
