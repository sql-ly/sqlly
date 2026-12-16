//! Observatory header, tabs, status, form, profile, versions and rules tabs.

use crate::lance::view_support::content_height;
use crate::lance::view_support::filling_grid;
use crate::lance::view_support::grid_rows_height;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{VerdictTone, verdict_line, verdict_line_keyed};

use super::*;

/// Norm statistics are seven fixed rows; this fits all of them.
const NORM_STATS_MAX_HEIGHT: f32 = 400.0;
/// Tallest the example-records grid grows before it scrolls inside itself.
const EXAMPLE_RECORDS_MAX_HEIGHT: f32 = 320.0;
/// The bins grid: two columns, so it ends near its content instead of
/// stretching the last column across the page.
const HISTOGRAM_BINS_MAX_WIDTH: f32 = 520.0;
const HISTOGRAM_BINS_MAX_HEIGHT: f32 = 420.0;

impl ObservatoryView {
    pub(super) fn historical(&self) -> bool {
        self.version.is_some()
    }

    pub(super) fn render_header(&self, tabs: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        // The page breadcrumb names the dataset version the profile reads.
        let profile_active = self.profile_operation.is_active();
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
                Button::new("observatory-refresh")
                    .disabled_why(reason(
                        self.load_operation.is_active(),
                        "lance.disabled_reason.busy",
                    ))
                    .label(crate::localization::text(
                        "lance.observatory.refresh_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
            )
            .child(if profile_active {
                Button::new("observatory-cancel")
                    .disabled_why(reason(
                        self.profile_operation.phase() == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text("lance.observatory.cancel_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.cancel_active_operation(cx);
                    }))
            } else {
                Button::new("observatory-profile")
                    // Filled until a profile exists; the tabs' own actions
                    // are the next step after that.
                    .when(self.report.is_none(), |button| button.primary())
                    .disabled_why(reason(
                        self.load_operation.is_active(),
                        "lance.disabled_reason.busy",
                    ))
                    .label(crate::localization::text(
                        "lance.observatory.profile_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.profile(cx)))
            })
            // The sub-tabs stand in for the tool's name.
            .map(|controls| crate::lance::view_support::tabbed_header(tabs, controls))
    }

    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        crate::lance::view_support::sub_tab_bar(
            "observatory-section-tabs",
            ObservatorySection::ALL
                .into_iter()
                .map(|section| crate::localization::text(section.tab_key())),
            self.section.index(),
            move |index, _, app| {
                if let Some(section) = ObservatorySection::at(*index) {
                    this.update(app, |this, cx| {
                        this.section = section;
                        cx.notify();
                    });
                }
            },
        )
        .into_any_element()
    }

    /// Announces a finished profile (its verdict, or why it failed) and a
    /// finished export once, in the words the panel shows. Nothing is final
    /// while the operation still runs.
    fn announce_outcomes(&self) {
        let profile = self
            .errors
            .profile
            .as_ref()
            .map(|error| {
                format!(
                    "{} {}",
                    crate::localization::text("lance.observatory.profile_failed"),
                    management_error_message(error)
                )
            })
            .or_else(|| self.report.as_deref().map(profile_verdict_sentence))
            .filter(|_| !self.profile_operation.is_active());
        let export = self
            .errors
            .export
            .as_ref()
            .map(|error| {
                format!(
                    "{} {}",
                    crate::localization::text("lance.observatory.export_failed"),
                    management_error_message(error)
                )
            })
            .or_else(|| {
                self.export_path.as_ref().map(|path| {
                    crate::localization::format("lance.observatory.exported", &[("path", path)])
                })
            })
            .filter(|_| !self.export_operation.is_active());
        self.announcer.observe("profile", profile.as_deref());
        self.announcer.observe("export", export.as_deref());
    }

    pub(super) fn render_status(&self) -> Vec<AnyElement> {
        self.announce_outcomes();
        let mut output = Vec::new();
        for (key, active) in [
            ("lance.observatory.loading", self.load_operation.is_active()),
            (
                "lance.observatory.profiling",
                self.profile_operation.is_active(),
            ),
            (
                "lance.observatory.looking_up",
                self.records_operation.is_active(),
            ),
            (
                "lance.observatory.exporting",
                self.export_operation.is_active(),
            ),
            (
                "lance.observatory.repair_previewing",
                self.repair_operation.is_active(),
            ),
        ] {
            if active {
                output.push(status_line(key, Theme::info()));
            }
        }
        if self.profile_operation.phase() == OperationPhase::Cancelled {
            output.push(status_line(
                "lance.observatory.profile_cancelled",
                Theme::text_dim(),
            ));
        }
        if let Some(error) = &self.errors.load {
            output.push(error_text(management_error_message(error)));
        }
        if let Some(error) = &self.errors.profile {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.observatory.profile_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.records {
            output.push(error_text(management_error_message(error)));
        }
        if let Some(error) = &self.errors.repair {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.observatory.repair_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.export {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.observatory.export_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.rules {
            output.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.observatory.rules_import_failed"),
                rules_error_text(error)
            )));
        }
        if let Some(path) = &self.export_path {
            output.push(path_status_line(
                "lance.observatory.exported",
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
        self.validation
            .map(|error| warning_text(validation_text(error)))
    }

    pub(super) fn form_disabled(&self) -> bool {
        self.profile_operation.is_active()
    }

    pub(super) fn render_form(&mut self, _cx: &mut Context<Self>) -> AnyElement {
        let disabled = self.form_disabled();
        // One wrapping row: three fixed columns stranded the seventh field
        // alone on a third line.
        let width = px(Theme::scaled(170.0));
        let sized = |control: AnyElement| div().w(width).child(control).into_any_element();
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(12.0)))
            .child(field(
                "lance.observatory.vector_column_label",
                sized(
                    Select::new(&self.vector_select)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .child(field(
                "lance.observatory.id_column_label",
                sized(
                    Select::new(&self.id_select)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .child(field(
                "lance.observatory.label_column_label",
                sized(
                    Select::new(&self.label_select)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .child(field(
                "lance.observatory.compare_version_label",
                sized(
                    Select::new(&self.compare_select)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .child(field(
                "lance.observatory.row_budget_label",
                sized(
                    Input::new(&self.row_budget_input)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .child(field(
                "lance.observatory.sample_budget_label",
                sized(
                    Input::new(&self.sample_budget_input)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .child(field(
                "lance.observatory.expected_dimensions_label",
                sized(
                    Input::new(&self.drift_controls.expected_dims_input)
                        .disabled(disabled)
                        .into_any_element(),
                ),
            ))
            .into_any_element()
    }

    pub(super) fn render_profile(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        // The answer first: what the profile found, or that none ran yet.
        body = body.child(match &self.report {
            Some(report) => render_profile_verdict(report),
            None => verdict_line(
                crate::localization::text("lance.observatory.no_report"),
                VerdictTone::Neutral,
            ),
        });
        if self.historical() {
            body = body.child(note_text("lance.observatory.historical_note"));
        }
        body = body.child(self.render_form(cx));
        let Some(report) = self.report.clone() else {
            return body.into_any_element();
        };
        // Storage, expected dimensions and model provenance share one
        // line under the form; the verdict already gives the dimensions.
        body = body.child(self.render_layout(&report, cx));
        if report.bounded_by_row_budget {
            body = body.child(warning_text(crate::localization::format(
                "lance.observatory.bounded_note",
                &[("rows", &crate::localization::count(report.scanned_rows))],
            )));
        }
        body = body.children(self.render_rerun_key(cx));
        // Only the checks that found something are listed; the rest
        // collapse into one line, with every check behind "Show all checks".
        let checks = anomaly_rows(&report).len();
        let quiet = checks - self.anomaly_shown.len().min(checks);
        body = body.child(section_label("lance.observatory.anomalies_label"));
        if let Some(grid) = &self.anomaly_grid {
            body = body.child(
                div()
                    .flex_shrink_0()
                    .w_full()
                    .h(px(grid_rows_height(grid, 16, cx)))
                    .child(filling_grid(grid)),
            );
        }
        if quiet > 0 && !self.show_all_checks {
            // "Other" only when some checks did find something above.
            body = body.child(note(if quiet == checks {
                crate::localization::format(
                    "lance.observatory.checks_none_found_all",
                    &[("count", quiet)],
                )
            } else {
                crate::localization::format(
                    "lance.observatory.checks_none_found",
                    &[("count", quiet)],
                )
            }));
        }
        body = body.child(disclosure_toggle(
            "observatory-show-all-checks",
            "lance.observatory.show_all_checks_toggle",
            self.show_all_checks,
            cx.listener(|this, _, _, cx| {
                this.show_all_checks = !this.show_all_checks;
                this.rebuild_anomaly_grid(cx);
                cx.notify();
            }),
        ));
        {
            body = body.child(disclosure_toggle(
                "observatory-anomaly-notes",
                "lance.observatory.anomaly_notes_toggle",
                self.anomaly_notes_open,
                cx.listener(|this, _, _, cx| {
                    this.anomaly_notes_open = !this.anomaly_notes_open;
                    cx.notify();
                }),
            ));
            if self.anomaly_notes_open {
                body = body.children(anomaly_rows(&report).into_iter().map(|row| {
                    note(format!(
                        "{}: {}",
                        crate::localization::text(row.kind.key()),
                        crate::localization::text(row.kind.note_key())
                    ))
                }));
            }
        }
        // With no anomaly listed there is nothing to show examples of, so
        // the button stays out rather than sitting disabled.
        if self.anomaly_grid.is_some() {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(Theme::scaled(8.0)))
                    .items_center()
                    .child(
                        Button::new("observatory-show-examples")
                            .disabled_why(reason(
                                self.records_operation.is_active(),
                                "lance.disabled_reason.busy",
                            ))
                            .label(crate::localization::text(
                                "lance.observatory.show_examples_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.look_up_examples(cx))),
                    ),
            );
        }
        // Right under the button that fills it, sized to its rows: a pane
        // that only took the space left at the bottom of this scrolling
        // page collapsed to nothing and could not be scrolled to.
        body = body.child(resizable_pane(
            "lance.observatory.records_label",
            self.record_grid.as_ref(),
            "lance.observatory.no_records",
            EXAMPLE_RECORDS_MAX_HEIGHT,
            cx,
        ));
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .gap(px(Theme::scaled(12.0)))
                .items_start()
                .child(resizable_pane(
                    "lance.observatory.labels_label",
                    self.label_grid.as_ref(),
                    "lance.observatory.no_labels",
                    170.0,
                    cx,
                ))
                // Seven fixed rows: sized to all of them so the statistics
                // never scroll inside the page.
                .child(resizable_pane(
                    "lance.observatory.norms_label",
                    self.stats_grid.as_ref(),
                    "lance.observatory.no_norms",
                    NORM_STATS_MAX_HEIGHT,
                    cx,
                )),
        );
        // The chart is the primary view; the per-bin counts behind it sit
        // under a collapsed disclosure instead of a second grid beside it.
        // In a row, so the pane's flex_1 widens it instead of stretching
        // it down the column.
        body = body.child(
            div()
                .flex()
                .flex_row()
                .w_full()
                .child(histogram_pane(report.norm_distribution.histogram.clone())),
        );
        if let Some(grid) = &self.histogram_grid {
            body = body.child(disclosure_toggle(
                "observatory-histogram-bins",
                "lance.observatory.histogram_label",
                self.histogram_bins_open,
                cx.listener(|this, _, _, cx| {
                    this.histogram_bins_open = !this.histogram_bins_open;
                    cx.notify();
                }),
            ));
            if self.histogram_bins_open {
                body = body.child(
                    div()
                        .flex_shrink_0()
                        .w_full()
                        .max_w(px(Theme::scaled(HISTOGRAM_BINS_MAX_WIDTH)))
                        .h(px(content_height(
                            grid,
                            Theme::scaled(HISTOGRAM_BINS_MAX_HEIGHT),
                            cx,
                        )))
                        .child(filling_grid(grid)),
                );
            }
        }
        body.into_any_element()
    }

    pub(super) fn render_versions(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)));
        body = body.child(self.render_form(cx));
        body = body.child(self.render_drift_signal(cx));
        body = body.child(section_label("lance.observatory.population_drift_label"));
        let Some(report) = self.report.clone() else {
            return body
                .child(empty_text("lance.observatory.no_report"))
                .into_any_element();
        };
        body = body.child(note_text("lance.observatory.compare_note"));
        let Some(drift) = report.drift.as_ref() else {
            return body
                .child(empty_text("lance.observatory.no_drift"))
                .into_any_element();
        };
        // The service's caveat is one fixed English sentence; word it from
        // the catalog so it follows the app language.
        if !drift.caveat.is_empty() {
            body = body.child(note(format!(
                "{} {}",
                crate::localization::text("lance.observatory.drift_caveat"),
                crate::localization::text("lance.observatory.version_drift_caveat")
            )));
        }
        body = body.child(resizable_pane(
            "lance.observatory.drift_label",
            self.drift_grid.as_ref(),
            "lance.observatory.no_drift",
            230.0,
            cx,
        ));
        body = body.child(note_text("lance.observatory.drift_flags_note"));
        body = body.child(resizable_pane(
            "lance.observatory.drift_flags_label",
            self.drift_flag_grid.as_ref(),
            "lance.observatory.no_drift_flags",
            150.0,
            cx,
        ));
        body = body.child(
            Button::new("observatory-show-changed")
                .disabled_why(
                    reason(
                        drift.changed_example_ids.is_empty(),
                        "lance.disabled_reason.observatory_no_changed",
                    )
                    .or_else(|| {
                        reason(
                            self.records_operation.is_active(),
                            "lance.disabled_reason.busy",
                        )
                    }),
                )
                .label(crate::localization::text(
                    "lance.observatory.show_changed_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.look_up_changed(cx))),
        );
        body.child(resizable_pane(
            "lance.observatory.records_label",
            self.record_grid.as_ref(),
            "lance.observatory.no_records",
            0.0,
            cx,
        ))
        .into_any_element()
    }

    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.syncing_controls = true;
        let schema = self.schema.as_ref();
        let choices = self.vector_choices();
        let vectors = choices
            .iter()
            .map(|choice| match choice.dimensions {
                Some(dimensions) => format!(
                    "{} ({})",
                    choice.path,
                    crate::localization::format(
                        "lance.index_lab.dimensions_suffix",
                        &[("dimensions", &dimensions.to_string())],
                    )
                ),
                None => format!(
                    "{} ({})",
                    choice.path,
                    crate::localization::text("lance.observatory.variable_length_suffix")
                ),
            })
            .collect::<Vec<_>>();
        let vector_index = self
            .form
            .vector_column
            .as_deref()
            .and_then(|selected| choices.iter().position(|choice| choice.path == selected));
        self.vector_select.update(cx, |select, cx| {
            select.set_items(vectors, window, cx);
            select.set_selected_index(vector_index.map(IndexPath::new), window, cx);
        });
        let ids = schema
            .map(|schema| schema.id_columns.clone())
            .unwrap_or_default();
        let id_index = self
            .form
            .id_column
            .as_deref()
            .and_then(|selected| ids.iter().position(|id| id == selected));
        self.id_select.update(cx, |select, cx| {
            select.set_items(ids, window, cx);
            select.set_selected_index(id_index.map(IndexPath::new), window, cx);
        });
        // The label column is optional, so the list starts with a "none"
        // entry and the form's column sits one position further down.
        let label_candidates = self.label_candidates();
        let label_items =
            std::iter::once(crate::localization::text("lance.observatory.no_label").to_string())
                .chain(label_candidates.iter().cloned())
                .collect::<Vec<_>>();
        let label_index = self
            .form
            .label_column
            .as_deref()
            .and_then(|selected| {
                label_candidates
                    .iter()
                    .position(|candidate| candidate == selected)
            })
            .map(|index| index + 1)
            .unwrap_or(0);
        self.label_select.update(cx, |select, cx| {
            select.set_items(label_items, window, cx);
            select.set_selected_index(Some(IndexPath::new(label_index)), window, cx);
        });
        let compare_items =
            std::iter::once(crate::localization::text("lance.observatory.no_compare").to_string())
                .chain(self.versions.iter().map(|version| format!("v{version}")))
                .collect::<Vec<_>>();
        let compare_index = self
            .form
            .compare_version
            .and_then(|selected| {
                self.versions
                    .iter()
                    .position(|version| *version == selected)
            })
            .map(|index| index + 1)
            .unwrap_or(0);
        self.compare_select.update(cx, |select, cx| {
            select.set_items(compare_items, window, cx);
            select.set_selected_index(Some(IndexPath::new(compare_index)), window, cx);
        });
        let row_budget = self.form.row_budget.clone();
        self.row_budget_input.update(cx, |input, cx| {
            input.set_value(row_budget, window, cx);
        });
        let sample_budget = self.form.sample_budget.clone();
        self.sample_budget_input.update(cx, |input, cx| {
            input.set_value(sample_budget, window, cx);
        });
        self.rule_controls
            .sync(self.rule_draft.kind, self.rule_draft.class, window, cx);
        self.sync_drift_controls(window, cx);
        self.syncing_controls = false;
        self.controls_dirty = false;
    }
}

/// The Profile tab's verdict sentence (see [`profile_verdict`]).
fn render_profile_verdict(report: &EmbeddingProfileReport) -> AnyElement {
    match profile_verdict_parts(report) {
        (None, text, tone) => verdict_line(text, tone),
        (Some(key), rest, tone) => verdict_line_keyed(key, rest, tone),
    }
}

/// The verdict as it is read out: the coloured key word, then the rest.
pub(super) fn profile_verdict_sentence(report: &EmbeddingProfileReport) -> String {
    match profile_verdict_parts(report) {
        (None, text, _) => text,
        (Some(key), rest, _) => format!("{key} {rest}"),
    }
}

/// The verdict's optional key word, its sentence and its tone.
fn profile_verdict_parts(report: &EmbeddingProfileReport) -> (Option<String>, String, VerdictTone) {
    match profile_verdict(report) {
        ProfileVerdict::Empty => (
            None,
            crate::localization::text("lance.observatory.verdict_empty"),
            VerdictTone::Neutral,
        ),
        ProfileVerdict::Clean {
            vectors,
            dimensions,
            checks,
        } => (
            None,
            crate::localization::format(
                "lance.observatory.verdict_clean",
                &[
                    ("vectors", crate::localization::count(vectors)),
                    ("dimensions", crate::localization::count(dimensions)),
                    ("checks", crate::localization::count(checks)),
                ],
            ),
            VerdictTone::Good,
        ),
        ProfileVerdict::Found {
            vectors,
            dimensions,
            checks,
            found,
        } => {
            let list = found
                .iter()
                .map(|(kind, count)| {
                    crate::localization::format(
                        "lance.observatory.verdict_found_item",
                        &[
                            ("name", crate::localization::text(kind.key())),
                            ("count", crate::localization::count(*count)),
                        ],
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            (
                Some(crate::localization::format(
                    "lance.observatory.verdict_found_key",
                    &[("found", found.len()), ("checks", checks)],
                )),
                crate::localization::format(
                    "lance.observatory.verdict_found_rest",
                    &[
                        ("list", list),
                        ("vectors", crate::localization::count(vectors)),
                        ("dimensions", crate::localization::count(dimensions)),
                    ],
                ),
                VerdictTone::Warning,
            )
        }
    }
}
