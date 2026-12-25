//! Maintenance header, status lines, action form and catalog review.

use sqlly_lance::jobs::RemoteMaintenanceState;

use super::capability_model::{RemoteStateTone, remote_state_tone};
use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason, writes_off_key};

impl LanceMaintenanceView {
    pub(super) fn render_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let operations = &self.operations;
        let active = operations.preview.is_active()
            || operations.commit.is_active()
            || operations.estimate.is_active()
            || operations.cleanup_plan.is_active()
            || operations.cleanup_run.is_active();
        let cancel_requested = [
            &operations.preview,
            &operations.commit,
            &operations.estimate,
            &operations.cleanup_plan,
            &operations.cleanup_run,
        ]
        .iter()
        .any(|operation| operation.phase() == OperationPhase::CancelRequested);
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
                div()
                    .flex_1()
                    .text_size(px(Theme::font_size()))
                    .child(crate::localization::text("lance.maintenance.title")),
            )
            // The page header's "Refresh table" reloads this panel; only a
            // running job needs a control here.
            .when(active, |element| {
                element.child(
                    Button::new("maintenance-cancel")
                        .disabled_why(reason(cancel_requested, "lance.disabled_reason.cancelling"))
                        .label(crate::localization::text("lance.maintenance.cancel_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancel_active_operation(cx);
                        })),
                )
            })
            .into_any_element()
    }

    pub(super) fn render_status(&self) -> Vec<AnyElement> {
        let mut output = Vec::new();
        for (key, active) in [
            (
                "lance.maintenance.loading",
                self.operations.load.is_active(),
            ),
            (
                "lance.maintenance.previewing",
                self.operations.preview.is_active(),
            ),
            (
                "lance.maintenance.committing",
                self.operations.commit.is_active(),
            ),
        ] {
            if active {
                output.push(status_line(key, Theme::info()));
            }
        }
        if let Some(key) = self.status {
            output.push(status_line(key, Theme::success()));
        }
        if let Some(receipt) = &self.receipt {
            let version = |value: Option<u64>| {
                value.map_or_else(|| "—".to_owned(), |version| version.to_string())
            };
            output.push(formatted(
                "lance.maintenance.receipt",
                &[
                    ("previous", &version(receipt.previous_version)),
                    ("new", &version(receipt.new_version)),
                ],
                Theme::success(),
            ));
        }
        for (error, key) in [
            (&self.errors.load, "lance.maintenance.load_failed"),
            (&self.errors.preview, "lance.maintenance.preview_failed"),
            (&self.errors.commit, "lance.maintenance.commit_failed"),
        ] {
            if let Some(error) = error {
                output.push(error_text(format!(
                    "{} {}",
                    crate::localization::text(key),
                    management_error_message(error)
                )));
            }
        }
        output
    }

    pub(super) fn render_remote_status(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.remote_status.is_none() && self.support.remote_guidance.is_none() {
            return div().into_any_element();
        }
        let loading = self.operations.load.is_active();
        let mut body: Vec<AnyElement> = Vec::new();
        body.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(Theme::scaled(8.0)))
                .child(section_title("lance.maintenance.remote_status_title"))
                .child(
                    Button::new("maintenance-refresh-remote")
                        .disabled_why(reason(loading, "lance.disabled_reason.busy"))
                        .label(crate::localization::text(
                            "lance.maintenance.remote_refresh_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.load(cx))),
                )
                .into_any_element(),
        );
        if let Some(status) = &self.remote_status {
            let color = match remote_state_tone(&status.state) {
                RemoteStateTone::Info => Theme::info(),
                RemoteStateTone::Success => Theme::success(),
                RemoteStateTone::Warning => Theme::warning(),
            };
            let state_text = match &status.state {
                RemoteMaintenanceState::ServerManaged => {
                    crate::localization::text("lance.maintenance.remote_state_server_managed")
                }
                RemoteMaintenanceState::IndexingInProgress { unindexed_rows } => {
                    crate::localization::format(
                        "lance.maintenance.remote_state_indexing",
                        &[("count", &unindexed_rows.to_string())],
                    )
                }
                RemoteMaintenanceState::CompactionRecommended {
                    num_fragments,
                    num_small_fragments,
                    ..
                } => crate::localization::format(
                    "lance.maintenance.remote_state_compaction_recommended",
                    &[
                        ("fragments", &num_fragments.to_string()),
                        ("small_fragments", &num_small_fragments.to_string()),
                    ],
                ),
                RemoteMaintenanceState::Healthy => {
                    crate::localization::text("lance.maintenance.remote_state_healthy")
                }
                RemoteMaintenanceState::Unavailable { reason } => crate::localization::format(
                    "lance.maintenance.remote_state_unavailable",
                    &[("reason", reason.as_str())],
                ),
            };
            body.push(div().text_color(color).child(state_text).into_any_element());
            if !status.guidance.is_empty() {
                body.push(note(status.guidance.clone()));
            }
            if status.compaction.num_fragments.is_some()
                || status.compaction.num_deleted_rows.is_some()
            {
                let dash = |v: Option<u64>| v.map_or_else(|| "—".to_owned(), |n| n.to_string());
                body.push(note(crate::localization::format(
                    "lance.maintenance.remote_compaction_stats",
                    &[
                        ("fragments", &dash(status.compaction.num_fragments)),
                        (
                            "small_fragments",
                            &dash(status.compaction.num_small_fragments),
                        ),
                        ("deleted_rows", &dash(status.compaction.num_deleted_rows)),
                    ],
                )));
            }
            for index in &status.indices {
                let indexed = index
                    .indexed_rows
                    .map_or_else(|| "—".to_owned(), |n| n.to_string());
                let line = if index.is_building {
                    let unindexed = index
                        .unindexed_rows
                        .map_or_else(|| "—".to_owned(), |n| n.to_string());
                    crate::localization::format(
                        "lance.maintenance.remote_index_building",
                        &[
                            ("name", index.name.as_str()),
                            ("index_type", index.index_type.as_str()),
                            ("indexed", &indexed),
                            ("unindexed", &unindexed),
                        ],
                    )
                } else {
                    crate::localization::format(
                        "lance.maintenance.remote_index_ready",
                        &[
                            ("name", index.name.as_str()),
                            ("index_type", index.index_type.as_str()),
                            ("indexed", &indexed),
                        ],
                    )
                };
                body.push(note(line));
            }
        } else if let Some(guidance) = &self.support.remote_guidance {
            body.push(note(guidance.clone()));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .p(px(Theme::scaled(12.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            .children(body)
            .into_any_element()
    }

    pub(super) fn render_form(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let disabled = self.operations.load.is_active()
            || self.operations.preview.is_active()
            || self.operations.writing();
        let mut rows: Vec<AnyElement> = Vec::new();
        let mut first = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_end()
            .gap(px(Theme::scaled(12.0)));
        first = first.child(field(
            "lance.maintenance.action_label",
            Select::new(&self.controls.action_select)
                .disabled(disabled)
                .into_any_element(),
        ));
        match self.form.action {
            MaintenanceAction::CreateIndex => {
                first = first
                    .child(field(
                        "lance.maintenance.index_type_label",
                        Select::new(&self.controls.index_type_select)
                            .disabled(disabled)
                            .into_any_element(),
                    ))
                    .child(field(
                        "lance.maintenance.column_label",
                        Select::new(&self.controls.column_select)
                            .disabled(disabled)
                            .into_any_element(),
                    ));
                rows.push(first.into_any_element());
                rows.push(note_text(self.form.index_type.help_key()));
                let mut second = div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(12.0)));
                if self.form.index_type.takes_partitions() {
                    second = second
                        .child(field(
                            "lance.maintenance.partitions_label",
                            Input::new(&self.controls.partitions_input)
                                .w(px(Theme::scaled(96.0)))
                                .disabled(disabled)
                                .into_any_element(),
                        ))
                        .child(field(
                            "lance.maintenance.metric_label",
                            Select::new(&self.controls.metric_select)
                                .disabled(disabled)
                                .into_any_element(),
                        ));
                }
                second = second.child(field(
                    "lance.maintenance.index_name_label",
                    Input::new(&self.controls.index_name_input)
                        .disabled(disabled)
                        .into_any_element(),
                ));
                rows.push(second.into_any_element());
                if self.form.index_type.is_full_text() {
                    rows.push(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_end()
                            .gap(px(Theme::scaled(12.0)))
                            .child(field(
                                "lance.maintenance.fts_language_label",
                                Select::new(&self.controls.fts_language_select)
                                    .disabled(disabled)
                                    .into_any_element(),
                            ))
                            .child(field(
                                "lance.maintenance.fts_tokenizer_label",
                                Select::new(&self.controls.fts_tokenizer_select)
                                    .disabled(disabled)
                                    .into_any_element(),
                            ))
                            .into_any_element(),
                    );
                    rows.push(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(Theme::scaled(12.0)))
                            .child(
                                Checkbox::new("maintenance-fts-stem")
                                    .label(crate::localization::text(
                                        "lance.maintenance.fts_stem_label",
                                    ))
                                    .checked(self.form.fts.stem)
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                                        this.form.fts.stem = *enabled;
                                        this.drop_review();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("maintenance-fts-with-position")
                                    .label(crate::localization::text(
                                        "lance.maintenance.fts_with_position_label",
                                    ))
                                    .checked(self.form.fts.with_position)
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                                        this.form.fts.with_position = *enabled;
                                        this.drop_review();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("maintenance-fts-remove-stop-words")
                                    .label(crate::localization::text(
                                        "lance.maintenance.fts_remove_stop_words_label",
                                    ))
                                    .checked(self.form.fts.remove_stop_words)
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                                        this.form.fts.remove_stop_words = *enabled;
                                        this.drop_review();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Checkbox::new("maintenance-fts-ascii-folding")
                                    .label(crate::localization::text(
                                        "lance.maintenance.fts_ascii_folding_label",
                                    ))
                                    .checked(self.form.fts.ascii_folding)
                                    .disabled(disabled)
                                    .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                                        this.form.fts.ascii_folding = *enabled;
                                        this.drop_review();
                                        cx.notify();
                                    })),
                            )
                            .into_any_element(),
                    );
                }
                rows.push(self.render_estimate(disabled, cx));
            }
            MaintenanceAction::DropIndex => {
                first = first.child(field(
                    "lance.maintenance.existing_index_label",
                    Select::new(&self.controls.existing_index_select)
                        .disabled(disabled)
                        .into_any_element(),
                ));
                rows.push(first.into_any_element());
                rows.push(warning_text(crate::localization::text(
                    "lance.maintenance.drop_warning",
                )));
            }
            MaintenanceAction::OptimizeIndices => {
                first = first.child(field(
                    "lance.maintenance.optimize_scope_label",
                    Select::new(&self.controls.optimize_scope_select)
                        .disabled(disabled)
                        .into_any_element(),
                ));
                rows.push(first.into_any_element());
                rows.push(
                    Checkbox::new("maintenance-retrain")
                        .label(crate::localization::text(
                            "lance.maintenance.optimize_retrain_label",
                        ))
                        .checked(self.form.retrain)
                        .disabled(disabled)
                        .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                            this.form.retrain = *enabled;
                            this.drop_review();
                            cx.notify();
                        }))
                        .into_any_element(),
                );
                rows.push(note_text(if self.form.retrain {
                    "lance.maintenance.optimize_retrain_note"
                } else {
                    "lance.maintenance.optimize_refresh_note"
                }));
            }
            MaintenanceAction::CompactTable => {
                rows.push(first.into_any_element());
                rows.push(note_text("lance.maintenance.compact_note"));
            }
        }
        if self.historical() {
            rows.push(warning_text(crate::localization::text(
                "lance.maintenance.historical_note",
            )));
        } else if !self.can_write {
            if !self.support.is_managed {
                rows.push(warning_text(crate::localization::text(if self.cloud {
                    "lance.disabled_reason.cloud_read_only"
                } else {
                    "lance.maintenance.not_writable_note"
                })));
            }
        } else if !self.support.catalog_actions {
            rows.push(warning_text(crate::localization::text(
                "lance.maintenance.catalog_needs_lancedb_note",
            )));
        }
        let index_maintenance = &self.support.index_maintenance;
        if let Some(notice) = index_maintenance.notice() {
            rows.push(note_text(notice.key()));
            rows.extend(index_maintenance.reason.clone().map(note));
        }
        rows.push(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("maintenance-preview")
                        .primary()
                        .disabled_why(
                            reason(disabled, "lance.disabled_reason.busy")
                                .or_else(|| {
                                    reason(self.historical(), "lance.disabled_reason.historical")
                                })
                                .or_else(|| {
                                    reason(
                                        self.review.is_some(),
                                        "lance.disabled_reason.maintenance_review_open",
                                    )
                                })
                                .or_else(|| {
                                    reason(
                                        self.schema.is_none(),
                                        "lance.disabled_reason.needs_schema",
                                    )
                                })
                                .or_else(|| reason(!self.can_write, writes_off_key(self.cloud)))
                                .or_else(|| {
                                    reason(
                                        !self.support.catalog_actions,
                                        "lance.disabled_reason.maintenance_unsupported",
                                    )
                                }),
                        )
                        .label(crate::localization::text(
                            "lance.maintenance.preview_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.preview(cx))),
                )
                .into_any_element(),
        );
        if let Some(validation) = self.validation {
            rows.push(warning_text(crate::localization::text(validation.key())));
        }
        if let Some(error) = &self.errors.estimate {
            rows.push(error_text(format!(
                "{} {}",
                crate::localization::text("lance.maintenance.estimate_failed"),
                management_error_message(error)
            )));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .children(rows)
            .into_any_element()
    }

    fn render_estimate(&self, disabled: bool, cx: &mut Context<Self>) -> AnyElement {
        let estimating = self.operations.estimate.is_active();
        let mut column = div().flex().flex_col().gap(px(Theme::scaled(4.0))).child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(Theme::scaled(8.0)))
                .child(
                    Button::new("maintenance-estimate")
                        .disabled_why(
                            reason(disabled || estimating, "lance.disabled_reason.busy").or_else(
                                || reason(self.historical(), "lance.disabled_reason.historical"),
                            ),
                        )
                        .label(crate::localization::text(
                            "lance.maintenance.estimate_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.estimate(cx))),
                )
                .child(note_text(if estimating {
                    "lance.maintenance.estimating"
                } else {
                    "lance.maintenance.estimate_hint"
                })),
        );
        if let Some(estimate) = &self.estimate {
            column = column.child(note(estimate_line(estimate)));
            if estimate_model::is_extrapolated(estimate) {
                column = column.child(warning_text(crate::localization::text(
                    "lance.maintenance.estimate_extrapolation_caveat",
                )));
            }
        }
        column.into_any_element()
    }

    pub(super) fn render_review(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(review) = self.review.as_ref() else {
            return div().into_any_element();
        };
        let committing = self.operations.commit.is_active();
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .p(px(Theme::scaled(12.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(6.0)))
            .child(section_title("lance.maintenance.review_label"))
            .child(note(review.preview.summary.clone()))
            .child(formatted(
                "lance.maintenance.observed_version",
                &[(
                    "version",
                    &review
                        .preview
                        .observed_version
                        .map_or_else(|| "—".to_owned(), |version| version.to_string()),
                )],
                Theme::info(),
            ))
            .child(formatted(
                "lance.maintenance.operation_hash",
                &[("hash", &review.preview.operation_hash)],
                Theme::text(),
            ))
            .child(field(
                "lance.maintenance.confirm_hash_label",
                Input::new(&self.controls.hash_input)
                    .disabled(committing)
                    .into_any_element(),
            ))
            .child(
                Checkbox::new("maintenance-approval")
                    .label(crate::localization::text(
                        "lance.maintenance.approval_label",
                    ))
                    .checked(review.one_time_approval)
                    .disabled(committing)
                    .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                        this.set_approval(*enabled, cx);
                    })),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(danger_style(
                        Button::new("maintenance-commit")
                            .label(crate::localization::text("lance.maintenance.commit_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.commit(cx))),
                        review.can_commit() && !committing,
                    ))
                    .child(
                        Button::new("maintenance-cancel-review")
                            .disabled_why(reason(committing, "lance.disabled_reason.busy"))
                            .label(crate::localization::text(
                                "lance.maintenance.cancel_review_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.cancel_review(cx))),
                    ),
            )
            .into_any_element()
    }
}

/// One status line built from a localized message with placeholders.
pub(super) fn formatted(
    key: &'static str,
    arguments: &[(&str, &str)],
    color: gpui::Hsla,
) -> AnyElement {
    div()
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(4.0)))
        .text_color(color)
        .child(crate::localization::format(key, arguments))
        .into_any_element()
}

pub(super) fn section_title(key: &'static str) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(crate::localization::text(key))
        .into_any_element()
}

fn estimate_line(estimate: &IndexBuildEstimate) -> String {
    use estimate_model::EstimateText;
    match estimate_model::estimate_text(estimate) {
        EstimateText::MeasuredWholeTable { rows, duration } => crate::localization::format(
            "lance.maintenance.estimate_measured_whole",
            &[("rows", &rows), ("duration", &duration)],
        ),
        EstimateText::Extrapolated {
            estimate,
            sample_rows,
            rows,
            duration,
        } => crate::localization::format(
            "lance.maintenance.estimate_extrapolated",
            &[
                ("estimate", &estimate),
                ("sample_rows", &sample_rows),
                ("rows", &rows),
                ("duration", &duration),
            ],
        ),
        EstimateText::EmptyTable => {
            crate::localization::text("lance.maintenance.estimate_unavailable_empty")
        }
        EstimateText::SampleTooSmall {
            sample_rows,
            required_rows,
        } => crate::localization::format(
            "lance.maintenance.estimate_unavailable_sample",
            &[
                ("sample_rows", &sample_rows),
                ("required_rows", &required_rows),
            ],
        ),
    }
}
