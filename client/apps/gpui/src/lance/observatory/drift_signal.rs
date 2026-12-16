//! Retrieval-drift signal (Versions tab) and the vector layout sections
//! (Profile tab): controls, the backend call, the judged-suite import and
//! the grids.

use crate::lance::view_support::{DisabledWhy as _, reason};
use sqlly_services::embedding_lab::{DriftCaveat, JudgedSuiteDrift, RetrievalDriftReport};

use super::drift_model::{
    DriftForm, LoadedSuite, StatRows, layout_sections, storage_key, value_with_interval,
    vector_choices,
};
use super::*;

/// Maximum judged-suite JSON file size accepted on import (16 MiB).
const MAX_SUITE_FILE_BYTES: u64 = 16 * 1024 * 1024;

pub(super) struct DriftControls {
    pub candidate_version_select: Entity<SelectState<Vec<String>>>,
    pub candidate_column_select: Entity<SelectState<Vec<String>>>,
    pub k_input: Entity<InputState>,
    pub anchors_input: Entity<InputState>,
    pub seed_input: Entity<InputState>,
    pub expected_dims_input: Entity<InputState>,
}

impl DriftControls {
    pub(super) fn new(
        window: &mut Window,
        cx: &mut Context<ObservatoryView>,
        subscriptions: &mut Vec<Subscription>,
    ) -> Self {
        let defaults = DriftForm::default();
        let candidate_version_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let candidate_column_select =
            cx.new(|cx| SelectState::new(Vec::<String>::new(), None, window, cx));
        let k_input = text_input(cx, window, &defaults.k);
        let anchors_input = text_input(cx, window, &defaults.anchors);
        let seed_input = text_input(cx, window, &defaults.seed);
        let expected_dims_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder(crate::localization::input_placeholder(
                window,
                cx,
                "lance.observatory.expected_dimensions_placeholder",
            ))
        });

        subscriptions.push(select_subscription(
            &candidate_version_select,
            window,
            cx,
            |this, index, _cx| {
                this.drift_form.candidate_version = if index == 0 {
                    None
                } else {
                    this.versions.get(index - 1).copied()
                };
                this.drift_validation = None;
            },
        ));
        subscriptions.push(select_subscription(
            &candidate_column_select,
            window,
            cx,
            |this, index, _cx| {
                this.drift_form.candidate_column = if index == 0 {
                    None
                } else {
                    this.vector_choices()
                        .get(index - 1)
                        .map(|choice| choice.path.clone())
                };
                this.drift_validation = None;
            },
        ));
        for (input, apply) in [
            (
                &k_input,
                (|this: &mut ObservatoryView, value: &str| this.drift_form.k = value.to_owned())
                    as fn(&mut ObservatoryView, &str),
            ),
            (&anchors_input, |this, value| {
                this.drift_form.anchors = value.to_owned()
            }),
            (&seed_input, |this, value| {
                this.drift_form.seed = value.to_owned()
            }),
        ] {
            subscriptions.push(change_subscription(
                input,
                window,
                cx,
                move |this, value, _cx| {
                    apply(this, value);
                    this.drift_validation = None;
                },
            ));
        }
        subscriptions.push(change_subscription(
            &expected_dims_input,
            window,
            cx,
            |this, value, _cx| {
                this.form.expected_dimensions = value.to_owned();
                this.validation = None;
                this.invalidate_report();
            },
        ));
        Self {
            candidate_version_select,
            candidate_column_select,
            k_input,
            anchors_input,
            seed_input,
            expected_dims_input,
        }
    }
}

fn stat_grid(rows: &StatRows, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if rows.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.observatory.statistic_column", "Utf8"),
        column("lance.observatory.value_column", "Utf8"),
    ];
    let data = rows
        .iter()
        .map(|(key, value)| {
            vec![
                CellValue::String(crate::localization::text(key).to_string()),
                CellValue::String(value.clone()),
            ]
        })
        .collect();
    build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )
}

fn anchor_grid(report: &RetrievalDriftReport, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if report.anchors.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.observatory.id_column", "Utf8"),
        column("lance.observatory.signal_shared_column", "UInt64"),
        column("lance.observatory.signal_recall_column", "Float64"),
        column("lance.observatory.signal_ndcg_column", "Float64"),
    ];
    let data = report
        .anchors
        .iter()
        .map(|anchor| {
            vec![
                CellValue::String(anchor.id.clone()),
                CellValue::I64(anchor.shared_neighbors as i64),
                CellValue::F64(anchor.recall_at_k),
                CellValue::F64(anchor.ndcg_at_k),
            ]
        })
        .collect();
    let grid = build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )?;
    // Recall and nDCG at the summary's four decimals, not the grid's six.
    crate::lance::view_support::score_columns(&grid, &[2, 3], cx);
    Some(grid)
}

fn judged_grid(judged: &JudgedSuiteDrift, cx: &mut App) -> Option<Entity<SqllyDataTable>> {
    if judged.metrics.is_empty() {
        return None;
    }
    let columns = vec![
        column("lance.observatory.signal_metric_column", "Utf8"),
        column("lance.observatory.signal_queries_column", "UInt64"),
        column("lance.observatory.signal_incomplete_column", "UInt64"),
        column("lance.observatory.signal_baseline_column", "Utf8"),
        column("lance.observatory.signal_candidate_column", "Utf8"),
        column("lance.observatory.signal_delta_column", "Utf8"),
    ];
    let mean = |value: Option<f64>| {
        value
            .map(|v| crate::lance::view_support::grid_decimal(v, 4))
            .unwrap_or_default()
    };
    let data = judged
        .metrics
        .iter()
        .map(|metric| {
            vec![
                CellValue::String(metric.metric.clone()),
                CellValue::I64(metric.queries as i64),
                CellValue::I64(metric.incomplete_queries as i64),
                CellValue::String(mean(metric.baseline_mean)),
                CellValue::String(mean(metric.candidate_mean)),
                CellValue::String(value_with_interval(
                    metric.mean_delta,
                    &metric.delta_interval,
                )),
            ]
        })
        .collect();
    build_result_grid(
        &ToolQuerySet {
            columns,
            rows: data,
        },
        cx,
    )
}

/// Height of a dimension-check pane. A pane showing only its
/// "not applicable" note sizes to that note; a fixed height left an empty
/// band under the sibling grid in the same row.
fn layout_pane_height(has_grid: bool, grid_height: f32) -> f32 {
    if has_grid { grid_height } else { 0.0 }
}

impl ObservatoryView {
    pub(super) fn vector_choices(&self) -> Vec<super::drift_model::VectorChoice> {
        self.schema.as_ref().map(vector_choices).unwrap_or_default()
    }

    pub(super) fn rebuild_layout_grids(&mut self, cx: &mut Context<Self>) {
        let (fixed, variable) = match &self.report {
            Some(report) => layout_sections(&report.vector_layout),
            None => (None, None),
        };
        // Every dimension-check value is a localized count or length, so the
        // Value column lines up on the right like the norm statistics.
        let mut numeric_grid = |rows: StatRows| {
            let grid = stat_grid(&rows, cx)?;
            crate::lance::view_support::right_aligned_text_columns(&grid, &[1], cx);
            Some(grid)
        };
        self.fixed_layout_grid = fixed.and_then(&mut numeric_grid);
        self.variable_layout_grid = variable.and_then(&mut numeric_grid);
    }

    pub(super) fn rebuild_drift_signal_grids(&mut self, cx: &mut Context<Self>) {
        let Some(report) = self.drift_report.as_ref() else {
            self.signal_grid = None;
            self.anchor_grid = None;
            self.judged_grid = None;
            return;
        };
        self.signal_grid = stat_grid(&super::drift_model::drift_summary_rows(report), cx);
        self.anchor_grid = anchor_grid(report, cx);
        self.judged_grid = report
            .judged
            .as_ref()
            .and_then(|judged| judged_grid(judged, cx));
    }

    pub(super) fn run_drift_signal(&mut self, cx: &mut Context<Self>) {
        let Some(backend) = self.backend.clone() else {
            return;
        };
        let Some(schema) = self.schema.as_ref() else {
            return;
        };
        let row_budget = crate::lance::view_support::parse_bounded_usize(
            &self.form.row_budget,
            1,
            MAX_PROFILE_ROW_BUDGET,
        )
        .unwrap_or(sqlly_services::embedding_lab::DEFAULT_PROFILE_ROW_BUDGET);
        let request = match self.drift_form.request(
            &self.table,
            self.version,
            schema.resolved_version,
            self.form.vector_column.as_deref(),
            self.form.id_column.as_deref(),
            row_budget,
        ) {
            Ok(request) => request,
            Err(error) => {
                self.drift_validation = Some(error);
                cx.notify();
                return;
            }
        };
        self.drift_validation = None;
        self.spawn_operation(
            |this| &mut this.drift_operation,
            move |cancellation| async move { backend.retrieval_drift(request, cancellation).await },
            |this, generation, result, cx| {
                match result {
                    Ok(report) => {
                        if !this.drift_operation.succeed(generation) {
                            return;
                        }
                        this.errors.drift = None;
                        this.drift_report = Some(report);
                        this.rebuild_drift_signal_grids(cx);
                    }
                    Err(error) => {
                        if !Self::fail(
                            &mut this.errors.drift,
                            &mut this.drift_operation,
                            generation,
                            error,
                        ) {
                            return;
                        }
                    }
                }
                cx.notify();
            },
            cx,
        );
    }

    pub(super) fn import_suite(&mut self, cx: &mut Context<Self>) {
        self.suite_prompt = Some(op_host::pick_file(
            cx,
            "lance.observatory.import_suite_prompt",
            |this, path, cx| {
                this.suite_prompt = None;
                this.read_suite(path, cx);
            },
        ));
    }

    fn read_suite(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        op_host::spawn_operation(
            self,
            cx,
            |this| &mut this.suite_operation,
            move |cancellation| async move {
                let json = op_host::read_bounded_text(&path, MAX_SUITE_FILE_BYTES, &cancellation)
                    .map_err(|error| match error {
                    op_host::BoundedReadError::Cancelled => None,
                    other => Some(format!("{}: {other}", path.display())),
                })?;
                if cancellation.is_cancelled() {
                    return Err(None);
                }
                LoadedSuite::from_json(&json).map_err(Some)
            },
            |this, generation, result, cx| {
                match result {
                    Ok(suite) => {
                        if !this.suite_operation.succeed(generation) {
                            return;
                        }
                        this.errors.suite = None;
                        this.drift_form.suite = Some(suite);
                        this.status = Some("lance.observatory.suite_imported");
                    }
                    Err(None) => {
                        let _ = this
                            .suite_operation
                            .fail(generation, LanceErrorKind::Cancelled);
                    }
                    Err(Some(error)) => {
                        if !this.suite_operation.succeed(generation) {
                            return;
                        }
                        this.errors.suite = Some(error);
                    }
                }
                cx.notify();
            },
        );
    }

    pub(super) fn look_up_anchor(&mut self, cx: &mut Context<Self>) {
        let Some(index) = self
            .anchor_grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
        else {
            self.status = Some("lance.observatory.select_anchor_first");
            cx.notify();
            return;
        };
        let Some(report) = self.drift_report.as_ref() else {
            return;
        };
        let Some(anchor) = report.anchors.get(index) else {
            return;
        };
        let (id, version) = (anchor.id.clone(), report.baseline.version);
        self.look_up(vec![id], Some(version), cx);
    }

    /// Storage type plus the fixed-size and variable-length dimension
    /// checks, each in its own section.
    pub(super) fn render_layout(&self, report: &EmbeddingProfileReport, cx: &App) -> AnyElement {
        let layout = &report.vector_layout;
        let source = if layout.expected_from_schema {
            "lance.observatory.layout_expected_schema"
        } else {
            "lance.observatory.layout_expected_request"
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(note(format!(
                "{} {}",
                crate::localization::format(
                    "lance.observatory.layout_summary",
                    &[
                        (
                            "storage",
                            &crate::localization::text(storage_key(layout.storage)),
                        ),
                        ("dimensions", &layout.expected_dimensions.to_string()),
                        ("source", &crate::localization::text(source)),
                    ],
                ),
                match &report.model_provenance {
                    None => crate::localization::text("lance.observatory.provenance_unknown")
                        .to_string(),
                    Some(model) => crate::localization::format(
                        "lance.observatory.provenance",
                        &[("model", model)],
                    ),
                },
            )))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(Theme::scaled(12.0)))
                    .items_start()
                    // Whole rows tall, and its last column fills its share
                    // of the row beside the variable-length pane.
                    .child(match &self.fixed_layout_grid {
                        Some(grid) => fitted_grid_pane(
                            "lance.observatory.layout_fixed_label",
                            grid,
                            8,
                            false,
                            cx,
                        ),
                        None => resizable_pane(
                            "lance.observatory.layout_fixed_label",
                            None,
                            "lance.observatory.layout_fixed_not_applicable",
                            0.0,
                            cx,
                        ),
                    })
                    // Never narrower than a readable column: with no room
                    // beside the fixed-size grid it wraps under it instead
                    // of squeezing its sentence to a word per line.
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_grow(1.0)
                            .flex_shrink(1.0)
                            .flex_basis(px(Theme::scaled(240.0)))
                            .min_w(px(Theme::scaled(240.0)))
                            .child(resizable_pane(
                                "lance.observatory.layout_variable_label",
                                self.variable_layout_grid.as_ref(),
                                "lance.observatory.layout_variable_not_applicable",
                                layout_pane_height(self.variable_layout_grid.is_some(), 200.0),
                                cx,
                            )),
                    ),
            )
            .into_any_element()
    }

    pub(super) fn render_drift_signal(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.drift_operation.is_active();
        let controls = &self.drift_controls;
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(section_label("lance.observatory.signal_label"))
            .child(note_text("lance.observatory.signal_note"))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.observatory.signal_candidate_version_label",
                        Select::new(&controls.candidate_version_select)
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.observatory.signal_candidate_column_label",
                        Select::new(&controls.candidate_column_select)
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.observatory.signal_k_label",
                        Input::new(&controls.k_input)
                            .w(px(Theme::scaled(70.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.observatory.signal_anchors_label",
                        Input::new(&controls.anchors_input)
                            .w(px(Theme::scaled(80.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.observatory.signal_seed_label",
                        Input::new(&controls.seed_input)
                            .w(px(Theme::scaled(110.0)))
                            .disabled(busy)
                            .into_any_element(),
                    )),
            );
        let suite_text = match &self.drift_form.suite {
            Some(suite) => crate::localization::format(
                "lance.observatory.suite_loaded",
                &[
                    (
                        "name",
                        &crate::lance::retrieval_backend::suite_display_name(&suite.name),
                    ),
                    ("count", &crate::localization::count(suite.queries.len())),
                ],
            ),
            None => crate::localization::text("lance.observatory.suite_none").to_string(),
        };
        body = body.child(
            div()
                .flex()
                .flex_row()
                .flex_wrap()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(if busy {
                    Button::new("observatory-signal-cancel")
                        .disabled_why(reason(
                            self.drift_operation.phase() == OperationPhase::CancelRequested,
                            "lance.disabled_reason.cancelling",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.signal_cancel_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_active_operation(cx);
                        }))
                } else {
                    Button::new("observatory-signal-run")
                        .primary()
                        .disabled_why(reason(
                            self.schema.is_none(),
                            "lance.disabled_reason.needs_schema",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.signal_run_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.run_drift_signal(cx)))
                })
                .child(
                    Button::new("observatory-suite-import")
                        .disabled_why(reason(
                            busy || self.suite_operation.is_active(),
                            "lance.disabled_reason.busy",
                        ))
                        .label(crate::localization::text(
                            "lance.observatory.import_suite_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.import_suite(cx))),
                )
                .child(
                    Button::new("observatory-suite-clear")
                        .disabled_why(reason(busy, "lance.disabled_reason.busy").or_else(|| {
                            reason(
                                self.drift_form.suite.is_none(),
                                "lance.disabled_reason.observatory_no_suite",
                            )
                        }))
                        .label(crate::localization::text(
                            "lance.observatory.clear_suite_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.drift_form.suite = None;
                            cx.notify();
                        })),
                )
                .child(note(suite_text)),
        );
        if let Some(error) = self.drift_validation {
            body = body.child(warning_text(drift_validation_text(error)));
        }
        if busy {
            body = body.child(status_line(
                "lance.observatory.signal_running",
                Theme::info(),
            ));
        }
        if self.drift_operation.phase() == OperationPhase::Cancelled {
            body = body.child(status_line(
                "lance.observatory.signal_cancelled",
                Theme::text_dim(),
            ));
        }
        if let Some(error) = &self.errors.drift {
            body = body.child(error_text(format!(
                "{} {}",
                crate::localization::text("lance.observatory.signal_failed"),
                management_error_message(error)
            )));
        }
        if let Some(error) = &self.errors.suite {
            body = body.child(error_text(crate::localization::format(
                "lance.observatory.suite_failed",
                &[("message", error)],
            )));
        }
        let Some(report) = self.drift_report.clone() else {
            return body
                .child(empty_text("lance.observatory.no_signal"))
                .into_any_element();
        };
        body = body.child(warning_text(
            crate::localization::text("lance.observatory.signal_not_proof").to_string(),
        ));
        for caveat in drift_caveat_lines(&report) {
            body = body.child(note(caveat));
        }
        body = body.child(resizable_pane(
            "lance.observatory.signal_summary_label",
            self.signal_grid.as_ref(),
            "lance.observatory.signal_summary_empty",
            200.0,
            cx,
        ));
        body = body.child(resizable_pane(
            "lance.observatory.signal_anchors_grid_label",
            self.anchor_grid.as_ref(),
            "lance.observatory.signal_no_anchors",
            200.0,
            cx,
        ));
        body = body.child(
            Button::new("observatory-signal-anchor-records")
                .disabled_why(
                    reason(
                        self.anchor_grid.is_none(),
                        "lance.disabled_reason.observatory_needs_signal",
                    )
                    .or_else(|| {
                        reason(
                            self.records_operation.is_active(),
                            "lance.disabled_reason.busy",
                        )
                    }),
                )
                .label(crate::localization::text(
                    "lance.observatory.signal_show_anchor_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.look_up_anchor(cx))),
        );
        if let Some(judged) = &report.judged {
            body = body.child(note(crate::localization::format(
                "lance.observatory.signal_judged_summary",
                &[
                    (
                        "evaluated",
                        &crate::localization::count(judged.evaluated_queries),
                    ),
                    ("skipped", &crate::localization::count(judged.skipped.len())),
                ],
            )));
            for skipped in judged.skipped.iter().take(10) {
                body = body.child(note(format!("{}: {}", skipped.query_id, skipped.reason)));
            }
            body = body.child(resizable_pane(
                "lance.observatory.signal_judged_label",
                self.judged_grid.as_ref(),
                "lance.observatory.signal_no_judged",
                170.0,
                cx,
            ));
        }
        body.into_any_element()
    }

    pub(super) fn sync_drift_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choices = self.vector_choices();
        self.drift_form.set_choices(&choices);
        let version_items = std::iter::once(
            crate::localization::text("lance.observatory.signal_same_version").to_string(),
        )
        .chain(self.versions.iter().map(|version| format!("v{version}")))
        .collect::<Vec<_>>();
        let version_index = self
            .drift_form
            .candidate_version
            .and_then(|selected| self.versions.iter().position(|v| *v == selected))
            .map_or(0, |index| index + 1);
        let column_items = std::iter::once(
            crate::localization::text("lance.observatory.signal_same_column").to_string(),
        )
        .chain(choices.iter().map(|choice| choice.path.clone()))
        .collect::<Vec<_>>();
        let column_index = self
            .drift_form
            .candidate_column
            .as_deref()
            .and_then(|selected| choices.iter().position(|choice| choice.path == selected))
            .map_or(0, |index| index + 1);
        for (select, items, index) in [
            (
                &self.drift_controls.candidate_version_select,
                version_items,
                version_index,
            ),
            (
                &self.drift_controls.candidate_column_select,
                column_items,
                column_index,
            ),
        ] {
            select.update(cx, |state, cx| {
                state.set_items(items, window, cx);
                state.set_selected_index(Some(IndexPath::new(index)), window, cx);
            });
        }
        for (input, value) in [
            (&self.drift_controls.k_input, self.drift_form.k.clone()),
            (
                &self.drift_controls.anchors_input,
                self.drift_form.anchors.clone(),
            ),
            (
                &self.drift_controls.seed_input,
                self.drift_form.seed.clone(),
            ),
            (
                &self.drift_controls.expected_dims_input,
                self.form.expected_dimensions.clone(),
            ),
        ] {
            input.update(cx, |state, cx| state.set_value(value, window, cx));
        }
    }
}

/// The report's caveats in the active language. "Not proof" is left out:
/// the warning above the caveats already says it. Older reports without
/// structured caveats keep their stored English lines.
fn drift_caveat_lines(report: &RetrievalDriftReport) -> Vec<String> {
    use crate::localization::{count, format, text};
    if report.caveat_kinds.is_empty() {
        return report.caveats.clone();
    }
    report
        .caveat_kinds
        .iter()
        .filter_map(|caveat| {
            Some(match caveat {
                DriftCaveat::NotProof => return None,
                DriftCaveat::BaselineIsReference => {
                    text("lance.observatory.drift_caveat_kind.baseline_is_reference")
                }
                DriftCaveat::IntervalMethod { anchors } => format(
                    "lance.observatory.drift_caveat_kind.interval_method",
                    &[("anchors", count(anchors))],
                ),
                DriftCaveat::SameColumn => text("lance.observatory.drift_caveat_kind.same_column"),
                DriftCaveat::DifferentColumns => {
                    text("lance.observatory.drift_caveat_kind.different_columns")
                }
                DriftCaveat::RoughInterval { anchors } => format(
                    "lance.observatory.drift_caveat_kind.rough_interval",
                    &[("anchors", count(anchors))],
                ),
                DriftCaveat::SampledCorpus { corpus_size, seed } => format(
                    "lance.observatory.drift_caveat_kind.sampled_corpus",
                    &[
                        ("corpus_size", count(corpus_size)),
                        ("seed", seed.to_string()),
                    ],
                ),
                DriftCaveat::OneSidedIds { count: ids } => format(
                    "lance.observatory.drift_caveat_kind.one_sided_ids",
                    &[("count", count(ids))],
                ),
                DriftCaveat::RowBudget { row_budget } => format(
                    "lance.observatory.drift_caveat_kind.row_budget",
                    &[("row_budget", count(row_budget))],
                ),
                DriftCaveat::SkippedRows {
                    baseline,
                    candidate,
                } => format(
                    "lance.observatory.drift_caveat_kind.skipped_rows",
                    &[
                        ("baseline", count(baseline)),
                        ("candidate", count(candidate)),
                    ],
                ),
                DriftCaveat::JudgedSharedSample => {
                    text("lance.observatory.drift_caveat_kind.judged_shared_sample")
                }
            })
        })
        .collect()
}

#[cfg(test)]
mod layout_pane_tests {
    use super::layout_pane_height;

    #[test]
    fn a_not_applicable_pane_reserves_no_height() {
        assert_eq!(layout_pane_height(false, 200.0), 0.0);
        assert_eq!(layout_pane_height(true, 130.0), 130.0);
    }
}
