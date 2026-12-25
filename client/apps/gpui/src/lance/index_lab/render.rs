//! Index Autopsy header, tabs, status, setup form and results.

use super::*;
use crate::lance::view_support::beside_inputs;
use crate::lance::view_support::{DisabledEdge as _, DisabledWhy as _, disabled_edge, reason};

impl IndexLabView {
    pub(super) fn render_header(&self, tabs: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        // The page breadcrumb names the dataset version; only a checkout
        // other than the tab's would be worth repeating here, and the lab
        // always runs at the tab's.
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .child(
                Button::new("index-lab-refresh")
                    .disabled_why(reason(
                        self.load_operation.is_active(),
                        "lance.disabled_reason.busy",
                    ))
                    .label(crate::localization::text("lance.index_lab.refresh_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .child(if self.run_operation.is_active() {
                Button::new("index-lab-cancel")
                    .disabled_why(reason(
                        self.cancel_requested(),
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text("lance.index_lab.cancel_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_operation(cx);
                    }))
            } else {
                let button = Button::new("index-lab-prepare");
                // Filled until a sample exists; then Run is the next step.
                let button = if self.prepared.is_none() {
                    button.primary()
                } else {
                    button
                };
                disabled_because(
                    disabled_edge(
                        button,
                        self.load_operation.is_active() || self.prepare_operation.is_active(),
                    ),
                    self.prepare_block_reason(),
                )
                .label(crate::localization::text("lance.index_lab.prepare_button"))
                .on_click(cx.listener(|this, _, _, cx| this.prepare(cx)))
            })
            // The sub-tabs stand in for the tool's name.
            .map(|controls| crate::lance::view_support::tabbed_header(tabs, controls))
    }

    fn prepare_block_reason(&self) -> Option<String> {
        self.historical()
            .then(|| crate::localization::text("lance.index_lab.prepare_historical_reason"))
    }

    pub(super) fn cancel_requested(&self) -> bool {
        [
            self.run_operation.phase(),
            self.rehearsal_operation.phase(),
            self.apply_operation.phase(),
        ]
        .into_iter()
        .any(|phase| phase == OperationPhase::CancelRequested)
    }

    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        crate::lance::view_support::sub_tab_bar(
            "index-lab-section-tabs",
            LabSection::ALL
                .into_iter()
                .map(|section| crate::localization::text(section.tab_key())),
            self.section.index(),
            move |index, _, app| {
                if let Some(section) = LabSection::at(*index) {
                    this.update(app, |this, cx| {
                        this.section = section;
                        this.validation = None;
                        this.rehearsal_validation = None;
                        cx.notify();
                    });
                }
            },
        )
        .into_any_element()
    }

    /// Announces a finished benchmark (its answer, or why it failed) and a
    /// finished export once, in the words the panel shows. Nothing is final
    /// while the operation still runs.
    fn announce_outcomes(&self) {
        let run = self
            .errors
            .run
            .as_ref()
            .map(|error| {
                format!(
                    "{} {}",
                    crate::localization::text("lance.index_lab.run_failed"),
                    management_error_message(error)
                )
            })
            .or_else(|| {
                self.report
                    .as_deref()
                    .and_then(ann_verdict)
                    .map(|verdict| ann_verdict_text(&verdict))
            })
            .filter(|_| !self.run_operation.is_active());
        let export = self
            .errors
            .export
            .as_ref()
            .map(|error| {
                format!(
                    "{} {}",
                    crate::localization::text("lance.index_lab.export_failed"),
                    management_error_message(error)
                )
            })
            .or_else(|| {
                self.export_path.as_ref().map(|path| {
                    crate::localization::format("lance.index_lab.exported", &[("path", path)])
                })
            })
            .filter(|_| !self.export_operation.is_active());
        self.announcer.observe("run", run.as_deref());
        self.announcer.observe("export", export.as_deref());
    }

    pub(super) fn render_status(&self) -> Vec<AnyElement> {
        self.announce_outcomes();
        let mut output = Vec::new();
        let running = [
            ("lance.index_lab.loading", self.load_operation.is_active()),
            (
                "lance.index_lab.preparing",
                self.prepare_operation.is_active(),
            ),
            ("lance.index_lab.running", self.run_operation.is_active()),
            (
                "lance.index_lab.rehearsing",
                self.rehearsal_operation.is_active(),
            ),
            ("lance.index_lab.applying", self.apply_operation.is_active()),
            (
                "lance.index_lab.exporting",
                self.export_operation.is_active(),
            ),
            (
                "lance.index_lab.looking_up",
                self.records_operation.is_active(),
            ),
            (
                "lance.index_lab.loading_fragments",
                self.storage_operation.is_active(),
            ),
            (
                "lance.index_lab.estimating",
                self.estimate_operation.is_active(),
            ),
        ];
        for (key, active) in running {
            if active {
                output.push(status_line(key, Theme::info()));
            }
        }
        for (key, phase) in [
            ("lance.index_lab.run_cancelled", self.run_operation.phase()),
            (
                "lance.index_lab.rehearsal_cancelled",
                self.rehearsal_operation.phase(),
            ),
            (
                "lance.index_lab.apply_cancelled",
                self.apply_operation.phase(),
            ),
        ] {
            if phase == OperationPhase::Cancelled {
                output.push(status_line(key, Theme::text_dim()));
            }
        }
        if let Some(error) = &self.errors.load {
            output.push(error_text(management_error_message(error)));
        }
        if let Some(error) = &self.errors.prepare {
            output.push(error_text(management_error_message(error)));
        }
        if let Some(error) = &self.errors.run {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.index_lab.run_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.rehearsal {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.index_lab.rehearsal_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.apply {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.index_lab.apply_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.export {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.index_lab.export_failed"),
                management_error_message(error)
            )));
        }
        for error in [
            &self.errors.records,
            &self.errors.storage,
            &self.errors.estimate,
        ]
        .into_iter()
        .flatten()
        {
            output.push(error_text(management_error_message(error)));
        }
        if let Some(path) = &self.export_path {
            output.push(path_status_line(
                "lance.index_lab.exported",
                path,
                Theme::success(),
            ));
        }
        if let Some(key) = self.status {
            output.push(status_line(key, Theme::text_dim()));
        }
        output
    }

    pub(super) fn render_validation(&self) -> Option<AnyElement> {
        let text = match (&self.validation, &self.rehearsal_validation) {
            (Some(error), _) => Some(validation_text(error)),
            (None, Some(error)) => Some(rehearsal_validation_text(*error)),
            (None, None) => None,
        }?;
        Some(warning_text(text))
    }

    pub(super) fn estimated_work(&self) -> String {
        match self.form.estimated_work() {
            Ok(work) => crate::localization::format(
                "lance.index_lab.estimated_work",
                &[
                    ("exact_scans", &crate::localization::count(work.exact_scans)),
                    (
                        "ann_searches",
                        &crate::localization::count(work.ann_searches),
                    ),
                    ("rows", &crate::localization::count(work.rows_read_at_most)),
                ],
            ),
            Err(_) => crate::localization::text("lance.index_lab.estimated_work_invalid"),
        }
    }

    pub(super) fn render_setup(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let disabled = self.prepare_operation.is_active() || self.run_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        if self.historical() {
            body = body.child(note_text("lance.index_lab.historical_note"));
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(Theme::scaled(8.0)))
                .child(field(
                    "lance.index_lab.vector_column_label",
                    Select::new(&self.vector_select)
                        .w(px(Theme::scaled(190.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.index_lab.id_column_label",
                    Select::new(&self.id_select)
                        .w(px(Theme::scaled(150.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.index_lab.metric_label",
                    Select::new(&self.metric_select)
                        .w(px(Theme::scaled(110.0)))
                        .into_any_element(),
                ))
                .child(field(
                    "lance.index_lab.top_k_label",
                    Input::new(&self.top_k_input)
                        .w(px(Theme::scaled(80.0)))
                        .into_any_element(),
                ))
                .child(
                    div().pb(px(Theme::scaled(6.0))).child(
                        Checkbox::new("index-lab-prefilter")
                            .label(crate::localization::text("lance.index_lab.prefilter_label"))
                            .checked(self.form.prefilter)
                            .disabled(disabled)
                            .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                                this.form.prefilter = *enabled;
                                this.invalidate_prepared();
                                cx.notify();
                            })),
                    ),
                ),
        );
        body = body.child(field(
            "lance.index_lab.filter_label",
            Input::new(&self.filter_input)
                .w(px(Theme::scaled(420.0)))
                .into_any_element(),
        ));
        body = body.child(section_label("lance.index_lab.sampling_label"));
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_end()
                .gap(px(Theme::scaled(12.0)))
                .child(sampling_field(
                    "lance.index_lab.query_budget_label",
                    Input::new(&self.query_budget_input)
                        .w(px(Theme::scaled(90.0)))
                        .into_any_element(),
                ))
                .child(sampling_field(
                    "lance.index_lab.candidate_budget_label",
                    Input::new(&self.candidate_budget_input)
                        .w(px(Theme::scaled(90.0)))
                        .into_any_element(),
                ))
                .child(sampling_field(
                    "lance.index_lab.row_budget_label",
                    Input::new(&self.row_budget_input)
                        .w(px(Theme::scaled(90.0)))
                        .into_any_element(),
                ))
                .child(sampling_field(
                    "lance.index_lab.seed_label",
                    Input::new(&self.seed_input)
                        .w(px(Theme::scaled(90.0)))
                        .into_any_element(),
                ))
                .child(sampling_field(
                    "lance.index_lab.repetitions_label",
                    Input::new(&self.repetitions_input)
                        .w(px(Theme::scaled(90.0)))
                        .into_any_element(),
                )),
        );
        body = body.child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(self.estimated_work()),
        );
        body = body.child(section_label("lance.index_lab.lanes_label"));
        let lanes: Vec<(&AnnLaneDraft, &LaneInputs)> = self
            .form
            .lanes
            .iter()
            .zip(self.lane_inputs.iter())
            .filter(|(lane, inputs)| lane.id == inputs.id)
            .collect();
        // One label column as wide as the widest lane name (and its
        // heading), in whole points, so every row's inputs line up.
        let label_width = lane_label_width(
            lanes
                .iter()
                .map(|(lane, _)| super::text::configuration_label(&lane.id)),
            cx,
        );
        for (index, (lane, inputs)) in lanes.iter().enumerate() {
            let id = lane.id.clone();
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.index_lab.lane_id_column",
                        div()
                            .w(px(label_width))
                            .h(px(Theme::scaled(28.0)))
                            .flex()
                            .items_center()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .child(super::text::configuration_label(&lane.id))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.index_lab.nprobes_column",
                        Input::new(&inputs.nprobes)
                            .w(px(Theme::scaled(110.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.index_lab.refine_column",
                        Input::new(&inputs.refine)
                            .w(px(Theme::scaled(110.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.index_lab.ef_column",
                        Input::new(&inputs.ef)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new(("index-lab-remove-lane", index))
                            .label(crate::localization::text(
                                "lance.index_lab.remove_lane_button",
                            ))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.remove_lane(&id, window, cx)
                            })),
                    )),
            );
        }
        body = body.child(
            div()
                .flex()
                .flex_row()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("index-lab-add-lane")
                        .label(crate::localization::text("lance.index_lab.add_lane_button"))
                        .on_click(cx.listener(|this, _, window, cx| this.add_lane(window, cx))),
                )
                .child(
                    Button::new("index-lab-add-sweep")
                        .label(crate::localization::text(
                            "lance.index_lab.add_sweep_button",
                        ))
                        .on_click(cx.listener(|this, _, window, cx| this.add_sweep(window, cx))),
                ),
        );
        // The run controls stay right under the lanes; the prepared sample
        // is listed below them so preparing never moves them.
        let consent = self.form.exact_scan_consent;
        let run_disabled = disabled || self.prepared.is_none() || !consent;
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Checkbox::new("index-lab-consent")
                        .label(crate::localization::format(
                            "lance.index_lab.consent_label",
                            &[("exact_scans", &self.exact_scans_text())],
                        ))
                        .checked(consent)
                        .disabled(disabled || self.prepared.is_none())
                        .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                            this.set_consent(*enabled, cx)
                        })),
                )
                .child(
                    disabled_because(
                        Button::new("index-lab-run").primary(),
                        if self.prepared.is_none() {
                            Some(crate::localization::text(
                                "lance.index_lab.run_needs_sample_reason",
                            ))
                        } else if !consent {
                            Some(crate::localization::text(
                                "lance.index_lab.run_needs_consent_reason",
                            ))
                        } else {
                            None
                        },
                    )
                    .disabled_edged(run_disabled)
                    .label(crate::localization::text("lance.index_lab.run_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
                ),
        );
        if let Some(element) = self.render_validation() {
            body = body.child(element);
        }
        if let Some(prepared) = &self.prepared {
            body = body.child(section_label("lance.index_lab.sample_label"));
            body = body.child(div().text_size(px(Theme::font_size_ratio(0.85))).child(
                crate::localization::format(
                    "lance.index_lab.sample_summary",
                    &[
                        (
                            "queries",
                            &crate::localization::count(prepared.sample.query_set.queries.len()),
                        ),
                        (
                            "candidates",
                            &crate::localization::count(prepared.sample.candidates.len()),
                        ),
                        (
                            "rows_examined",
                            &crate::localization::count(prepared.sample.rows_examined),
                        ),
                        (
                            "rejected",
                            &crate::localization::count(prepared.sample.rejected_rows),
                        ),
                    ],
                ),
            ));
            if prepared.sample.issues_truncated {
                body = body.child(note_text("lance.index_lab.issues_truncated"));
            }
            let grid = self.issue_grid.clone();
            // A plain wrapper: the pane grows to fill a flex column, which
            // pushed the run controls to the bottom of the page.
            body = body.child(div().child(resizable_pane(
                "lance.index_lab.issues_label",
                grid.as_ref(),
                "lance.index_lab.no_issues",
                150.0,
                cx,
            )));
        }
        body.into_any_element()
    }

    pub(super) fn exact_scans_text(&self) -> String {
        self.form
            .estimated_work()
            .map(|work| work.exact_scans.to_string())
            .unwrap_or_default()
    }

    pub(super) fn render_results(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.report.is_none() {
            return self.render_empty("lance.index_lab.no_report");
        }
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        // The answer first, above the actions and the evidence.
        let verdict =
            self.report.as_deref().and_then(ann_verdict).map(|verdict| {
                verdict_line(ann_verdict_text(&verdict), verdict_tone(verdict.case()))
            });
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("index-lab-export")
                        .disabled_why(reason(
                            self.export_operation.is_active(),
                            "lance.disabled_reason.busy",
                        ))
                        .label(crate::localization::text("lance.index_lab.export_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.export_report(false, cx))),
                )
                .child(
                    Button::new("index-lab-use-configuration")
                        .label(crate::localization::text(
                            "lance.index_lab.use_configuration_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.select_configuration_row(cx))),
                ),
        );
        let has_caveats = self
            .report
            .as_ref()
            .is_some_and(|report| !report.caveats.is_empty());
        if has_caveats {
            body = body.child(disclosure_toggle(
                "index-lab-caveats",
                "lance.index_lab.about_numbers_toggle",
                self.caveats_open,
                cx.listener(|this, _, _, cx| {
                    this.caveats_open = !this.caveats_open;
                    cx.notify();
                }),
            ));
            // The service's report caveats are fixed English sentences;
            // word them from the catalog so they follow the app language.
            if self.caveats_open {
                for key in [
                    "lance.index_lab.report_caveat.recall_reference",
                    "lance.index_lab.report_caveat.fixed_k_ties",
                    "lance.index_lab.report_caveat.exact_budget",
                    "lance.index_lab.report_caveat.latency_scope",
                ] {
                    body = body.child(note_text(key));
                }
            }
        }
        body = body.child(self.render_objective(cx));
        // The chart and Configurations each take the full width, one above
        // the other: side by side the grid's columns were cut off at the
        // pane's edge. The grid is as tall as its rows (capped), and the
        // Queries grid below takes the height that is left.
        body = body
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_shrink_0()
                    .child(chart_pane(Arc::clone(&self.chart))),
            )
            .child(sized_grid_pane(
                "lance.index_lab.configurations_label",
                self.configuration_grid.as_ref(),
                "lance.index_lab.no_configurations",
                CHART_PANE_HEIGHT,
                cx,
            ));
        // The per-query actions sit on the Queries heading row, beside the
        // grid they act on, and say why they are disabled.
        // With no query rows there is nothing to select, so say that.
        // The buttons act on a listed row only: with every query clean and
        // folded away there is none, so they say how to list one.
        let no_query = (self.listed_query(cx).is_none()).then(|| {
            crate::localization::text(if self.query_rows.is_empty() {
                "lance.index_lab.no_queries"
            } else if self.listed_query_count() == 0 {
                "lance.index_lab.no_listed_query_reason"
            } else {
                "lance.index_lab.select_query_reason"
            })
        });
        let problem_queries = problem_query_count(&self.query_rows);
        let lookup_block = no_query.clone().or_else(|| {
            self.records_operation
                .is_active()
                .then(|| crate::localization::text("lance.index_lab.lookup_running_reason"))
        });
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    div()
                        .flex_1()
                        .child(section_label("lance.index_lab.queries_label")),
                )
                // Clean queries are folded away until asked for; the toggle
                // only shows when there are some to fold.
                .children((problem_queries < self.query_rows.len()).then(|| {
                    Button::new("index-lab-all-queries")
                        .label(if self.show_all_queries {
                            crate::localization::text("lance.index_lab.show_problem_queries")
                        } else {
                            crate::localization::format(
                                "lance.index_lab.show_all_queries",
                                &[("count", crate::localization::count(self.query_rows.len()))],
                            )
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_all_queries(cx)))
                }))
                .child(
                    disabled_because(Button::new("index-lab-show-evidence"), no_query)
                        .label(crate::localization::text(
                            "lance.index_lab.show_evidence_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.show_evidence(cx))),
                )
                .child(
                    disabled_because(Button::new("index-lab-lookup-missed"), lookup_block)
                        .label(crate::localization::text(
                            "lance.index_lab.lookup_missed_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.look_up_listed_missed(cx))),
                ),
        );
        body = body.child(match &self.query_grid {
            Some(grid) => div()
                .flex_1()
                .min_h(px(Theme::scaled(170.0)))
                .child(filling_grid(grid))
                .into_any_element(),
            // Every query is clean and folded away: one line says so.
            None if !self.query_rows.is_empty() => empty_text("lance.index_lab.queries_all_clean"),
            None => empty_text("lance.index_lab.no_queries"),
        });
        if let Some(element) = self.render_validation() {
            body = body.child(element);
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .children(verdict.map(crate::lance::view_support::verdict_inset))
            .child(body)
            .into_any_element()
    }
}

/// The Results tab's answer sentence, as shown and as announced.
fn ann_verdict_text(verdict: &index_lab_model::AnnVerdict) -> String {
    let configuration = &super::text::configuration_label(&verdict.configuration);
    let delta = verdict.delta_text();
    let loss = verdict.loss_text();
    let k = verdict.k.to_string();
    match verdict.case() {
        VerdictCase::SlowerLossless => crate::localization::format(
            "lance.index_lab.verdict_slower_no_loss",
            &[("configuration", configuration), ("delta", &delta)],
        ),
        VerdictCase::SlowerLossy => crate::localization::format(
            "lance.index_lab.verdict_slower_with_loss",
            &[
                ("configuration", configuration),
                ("delta", &delta),
                ("loss", &loss),
                ("k", &k),
            ],
        ),
        VerdictCase::FasterLossless => crate::localization::format(
            "lance.index_lab.verdict_faster_no_loss",
            &[("configuration", configuration), ("delta", &delta)],
        ),
        VerdictCase::FasterLossy => crate::localization::format(
            "lance.index_lab.verdict_faster_with_loss",
            &[
                ("configuration", configuration),
                ("delta", &delta),
                ("loss", &loss),
                ("k", &k),
            ],
        ),
    }
}

/// A Sampling field whose label never runs into its neighbour: the inputs
/// are narrow (90 points) and German labels such as "Kandidatenvektoren"
/// are wider, so the label keeps one line and sets the field's width.
fn sampling_field(label_key: &'static str, control: AnyElement) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .gap(px(Theme::scaled(2.0)))
        .child(
            div()
                .whitespace_nowrap()
                .text_size(px(Theme::font_size_ratio(0.8)))
                .text_color(Theme::text_dim())
                .child(crate::localization::text(label_key)),
        )
        .child(control)
        .into_any_element()
}

/// The lane-name column's width in whole points: the widest of the lane
/// names (at the row's text size) and the column heading (at the field
/// label size), so the inputs after it start at the same x on every row
/// instead of shifting with each name's length.
fn lane_label_width(labels: impl Iterator<Item = String>, cx: &App) -> f32 {
    let text_system = cx.text_system();
    let font_id = text_system.resolve_font(&Theme::ui_font());
    let width = |text: &str, ratio: f32| -> f32 {
        let size = px(Theme::font_size_ratio(ratio));
        text.chars()
            .map(|ch| {
                text_system
                    .advance(font_id, size, ch)
                    .map_or(0.0, |advance| f32::from(advance.width))
            })
            .sum()
    };
    let heading = width(
        &crate::localization::text("lance.index_lab.lane_id_column"),
        0.8,
    );
    let widest = labels
        .map(|label| width(&label, 0.85))
        .fold(heading, f32::max);
    // A point of slack for kerning the per-glyph sum does not see.
    (widest + Theme::scaled(1.0)).ceil()
}
