//! Detective header, tabs, query tab, operation/error/empty states and the
//! export status line.

use super::*;
use crate::lance::view_support::WholePointSize as _;
use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui_component::checkbox::Checkbox;

impl RetrievalDetectiveView {
    pub(super) fn sync_controls(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.controls_dirty {
            return;
        }
        self.syncing_controls = true;
        self.vector_input.update(cx, |input, cx| {
            input.set_value(self.form.vector_json.clone(), window, cx);
        });
        self.expected_id_input.update(cx, |input, cx| {
            input.set_value(self.form.expected_id.clone(), window, cx);
        });
        self.id_column_input.update(cx, |input, cx| {
            input.set_value(self.form.id_column.clone(), window, cx);
        });
        self.text_column_input.update(cx, |input, cx| {
            input.set_value(self.form.text_column.clone(), window, cx);
        });
        self.filter_input.update(cx, |input, cx| {
            input.set_value(self.form.filter_expression.clone(), window, cx);
        });
        self.top_k_input.update(cx, |input, cx| {
            input.set_value(self.form.top_k.clone(), window, cx);
        });
        self.counterfactual_top_k_input.update(cx, |input, cx| {
            input.set_value(self.form.top_k.clone(), window, cx);
        });
        self.metric_select.update(cx, |select, cx| {
            let index = match self.form.metric {
                VectorMetric::Euclidean => Some(0),
                VectorMetric::Cosine => Some(1),
                VectorMetric::DotProduct => Some(2),
                VectorMetric::Hamming => None,
            };
            select.set_selected_index(index.map(IndexPath::new), window, cx);
        });
        self.execution_select.update(cx, |select, cx| {
            select.set_selected_index(
                Some(IndexPath::new(execution_index(self.form.execution))),
                window,
                cx,
            );
        });
        let filter_values = self
            .original_run
            .as_ref()
            .map(initial_filter_values)
            .unwrap_or_default();
        self.counterfactual_filter_value_input
            .update(cx, |input, cx| {
                input.set_value(filter_values, window, cx);
            });
        self.sync_source_controls(window, cx);
        self.syncing_controls = false;
        self.controls_dirty = false;
    }

    pub(super) fn render_header(&self, tabs: AnyElement, cx: &mut Context<Self>) -> AnyElement {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            // The original run follows the latest Search-tab run unless kept.
            .children(self.search_follow.has_waiting_search().then(|| {
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::warning())
                    .child(crate::localization::text(
                        "lance.detective.newer_search_waiting",
                    ))
            }))
            .child(
                Checkbox::new("detective-keep-search")
                    .label(crate::localization::text(
                        "lance.detective.keep_search_checkbox",
                    ))
                    .checked(self.search_follow.is_pinned())
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.set_keep_search(*checked, cx);
                    })),
            )
            // The breadcrumb already names the tab's version; repeat it here
            // only when a replay runs against a different one, and say where
            // that version came from and where the table is now.
            .children(
                (self.form.template.resolved_dataset.version != self.tab_version).then(|| {
                    let version = self.form.template.resolved_dataset.version;
                    let key = if self.trace_version == Some(version) {
                        "lance.detective.dataset_version_from_trace"
                    } else {
                        "lance.detective.dataset_version"
                    };
                    div()
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .text_color(Theme::text_dim())
                        .child(crate::localization::format(
                            key,
                            &[
                                ("version", &version.to_string()),
                                ("table_version", &self.tab_version.to_string()),
                            ],
                        ))
                }),
            )
            .child(
                disabled_because(
                    Button::new("detective-open-replay"),
                    self.replay_operation
                        .is_active()
                        .then(|| crate::localization::text("lance.detective.replay_opening")),
                )
                .label(crate::localization::text(
                    "lance.detective.open_replay_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| this.choose_replay(cx))),
            )
            // Only while an export runs; a permanently disabled button read
            // as a stuck export.
            .when(self.export_operation.is_active(), |header| {
                header.child(cancel_button(
                    "detective-cancel-export",
                    "lance.detective.cancel_export_button",
                    self.export_operation.phase() == OperationPhase::CancelRequested,
                    cx.listener(|this, _, _, cx| {
                        this.export_operation.cancel();
                        cx.notify();
                    }),
                ))
            })
            // The sub-tabs stand in for the tool's name.
            .map(|controls| crate::lance::view_support::tabbed_header(tabs, controls))
    }

    pub(super) fn render_tabs(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let this = cx.entity();
        crate::lance::view_support::sub_tab_bar(
            "detective-section-tabs",
            [
                crate::localization::text("lance.detective.query_tab"),
                crate::localization::text("lance.detective.diagnosis_tab"),
                crate::localization::text("lance.detective.counterfactual_tab"),
            ],
            self.section.index(),
            move |index, _, app| {
                if let Some(section) = DetectiveSection::at(*index) {
                    this.update(app, |this, cx| {
                        this.section = section;
                        this.validation = None;
                        cx.notify();
                    });
                }
            },
        )
        .into_any_element()
    }

    pub(super) fn render_query(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let controls = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .border_b_1()
            .border_color(Theme::border())
            .children(self.render_source(cx))
            .child(field(
                "lance.detective.vector_label",
                Textarea::new(&self.vector_input).into_any_element(),
            ))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.detective.metric_label",
                        Select::new(&self.metric_select)
                            .w(px(Theme::scaled(130.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.detective.execution_label",
                        Select::new(&self.execution_select)
                            .w(px(Theme::scaled(160.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.detective.query_filter_label",
                        Input::new(&self.filter_input)
                            .w(px(Theme::scaled(220.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.detective.top_k_label",
                        Input::new(&self.top_k_input)
                            .w(px(Theme::scaled(90.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(if self.search_operation.is_active() {
                        cancel_button(
                            "detective-cancel-search",
                            "lance.detective.cancel_search_button",
                            self.search_operation.phase() == OperationPhase::CancelRequested,
                            cx.listener(|this, _, _, cx| {
                                this.search_operation.cancel();
                                cx.notify();
                            }),
                        )
                    } else {
                        primary_row_button(
                            "detective-run-search",
                            "lance.detective.run_search_button",
                            false,
                            cx.listener(|this, _, _, cx| this.run_search(cx)),
                        )
                    }))
                    .child(beside_inputs(self.render_open_in_search(cx))),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.detective.expected_id_label",
                        Input::new(&self.expected_id_input)
                            .w(px(Theme::scaled(180.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.detective.id_column_label",
                        Input::new(&self.id_column_input)
                            .w(px(Theme::scaled(150.0)))
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.detective.text_column_label",
                        Input::new(&self.text_column_input)
                            .w(px(Theme::scaled(150.0)))
                            .into_any_element(),
                    ))
                    .child(beside_inputs(if self.diagnosis_operation.is_active() {
                        cancel_button(
                            "detective-cancel-diagnosis-query",
                            "lance.detective.cancel_diagnosis_button",
                            self.diagnosis_operation.phase() == OperationPhase::CancelRequested,
                            cx.listener(|this, _, _, cx| {
                                this.diagnosis_operation.cancel();
                                cx.notify();
                            }),
                        )
                    } else {
                        natural_width(
                            Button::new("detective-run-diagnosis-query")
                                .label(crate::localization::text(
                                    "lance.detective.run_diagnosis_button",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.section = DetectiveSection::Diagnosis;
                                    this.run_diagnosis(cx);
                                })),
                        )
                    })),
            )
            .into_any_element();
        let body = if let Some(error) = &self.search_error {
            self.render_error(error, DetectiveOperation::Search, cx)
        } else if self.search_operation.is_active()
            || self.search_operation.phase() == OperationPhase::Cancelled
        {
            self.render_operation(DetectiveOperation::Search, cx)
        } else if let Some(run) = &self.original_run {
            self.render_original_results(run, cx)
        } else {
            self.render_query_next_step(cx)
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(controls)
            .children(self.render_replay_status())
            .children(self.validation.as_ref().map(validation_text))
            .child(body)
            .into_any_element()
    }

    /// Loading, failure or success of "Open saved replay".
    pub(super) fn render_replay_status(&self) -> Option<AnyElement> {
        let (text, color) = if self.replay_operation.is_active() {
            (
                crate::localization::text("lance.detective.replay_loading"),
                Theme::text_dim(),
            )
        } else if let Some(error) = &self.replay_error {
            (replay_error_text(error), Theme::error())
        } else if let Some((record_id, version)) = &self.replay_loaded {
            (
                crate::localization::format(
                    "lance.detective.replay_loaded",
                    &[("record_id", record_id), ("version", &version.to_string())],
                ),
                Theme::success(),
            )
        } else {
            return None;
        };
        Some(
            div()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(4.0)))
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(color)
                .child(text)
                .into_any_element(),
        )
    }

    pub(super) fn render_original_results(
        &self,
        run: &SearchRun,
        _cx: &mut Context<Self>,
    ) -> AnyElement {
        let summary = div()
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(4.0)))
            .text_size(px(Theme::font_size_ratio(0.85)))
            .text_color(Theme::text_dim())
            .child(crate::localization::format(
                "lance.detective.original_summary",
                &[
                    (
                        "count",
                        &crate::localization::count(run.outcome().observed_hits().len()),
                    ),
                    (
                        "latency_ms",
                        &latency_text(
                            run.timing()
                                .filter(|timing| timing.source == LatencySource::Measured)
                                .map(|timing| timing.nanos),
                        ),
                    ),
                ],
            ))
            .into_any_element();
        let body = if run.outcome().observed_hits().is_empty() {
            self.render_empty("lance.detective.original_results_empty")
        } else if let Some(grid) = &self.original_grid {
            div()
                .flex_1()
                .min_h_0()
                .child(filling_grid(grid))
                .into_any_element()
        } else {
            self.render_empty("lance.detective.original_results_empty")
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(summary)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_operation(
        &self,
        operation: DetectiveOperation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.operation(operation);
        let phase = state.phase();
        let message = if phase == OperationPhase::Cancelled {
            cancelled_key(operation)
        } else if phase == OperationPhase::CancelRequested {
            "lance.detective.cancel_requested"
        } else {
            loading_key(operation)
        };
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(16.0)))
            .child(crate::localization::text(message))
            .child(
                Button::new(("detective-operation", operation_index(operation)))
                    .small_whole()
                    .disabled_why(reason(
                        phase == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text(
                        if phase == OperationPhase::Cancelled {
                            "lance.detective.retry_button"
                        } else {
                            "lance.detective.cancel_button"
                        },
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if phase == OperationPhase::Cancelled {
                            this.retry(operation, cx);
                        } else {
                            this.operation_mut(operation).cancel();
                            cx.notify();
                        }
                    })),
            )
            .into_any_element()
    }

    pub(super) fn render_error(
        &self,
        error: &BackendError,
        operation: DetectiveOperation,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(16.0)))
            .child(
                div()
                    .text_color(Theme::error())
                    .child(crate::localization::format(
                        "lance.detective.operation_failed",
                        &[("error", &error.message)],
                    )),
            )
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.85)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "lance.detective.error_next_action",
                    )),
            )
            .child(
                Button::new(("detective-retry", operation_index(operation)))
                    .label(crate::localization::text(
                        "lance.detective.retry_failed_button",
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| this.retry(operation, cx))),
            )
            .into_any_element()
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

    /// Why Export replay / Export code are disabled, if they are.
    pub(super) fn export_block_reason(&self) -> Option<String> {
        if self.export_operation.is_active() {
            Some(crate::localization::text(
                "lance.detective.export_running_reason",
            ))
        } else if self.original_run.is_none() {
            Some(crate::localization::text(
                "lance.detective.export_needs_search_reason",
            ))
        } else {
            None
        }
    }

    pub(super) fn render_export_status(&self) -> Option<AnyElement> {
        if self.export_operation.is_active() {
            return Some(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        if self.export_operation.phase() == OperationPhase::CancelRequested {
                            "lance.detective.export_cancel_requested"
                        } else {
                            "lance.detective.export_running"
                        },
                    ))
                    .into_any_element(),
            );
        }
        if self.export_operation.phase() == OperationPhase::Cancelled {
            return Some(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "lance.detective.export_cancelled",
                    ))
                    .into_any_element(),
            );
        }
        if let Some(error) = &self.export_error {
            return Some(
                div()
                    .px(px(Theme::scaled(12.0)))
                    .py(px(Theme::scaled(4.0)))
                    .text_color(Theme::error())
                    .child(crate::localization::format(
                        "lance.detective.export_failed",
                        &[("error", &error.message)],
                    ))
                    .into_any_element(),
            );
        }
        self.export_success.as_ref().map(|success| {
            let key = if success.replay {
                "lance.detective.replay_exported"
            } else {
                "lance.detective.code_exported"
            };
            div()
                .px(px(Theme::scaled(12.0)))
                .py(px(Theme::scaled(4.0)))
                .text_color(Theme::success())
                .child(crate::localization::format(key, &[("path", &success.path)]))
                .into_any_element()
        })
    }
}
