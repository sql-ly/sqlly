//! The Change rows tab: form, preview samples and commit controls.

use super::*;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{disabled_because, natural_width};

impl LanceManagementView {
    pub(super) fn render_mutation(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.commit_operation.is_active();
        let append_missing =
            self.form.kind.needs_import_batches() && self.prepared_import.is_none();
        let mut form = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.management.operation_label",
                        Select::new(&self.kind_select)
                            .w(px(Theme::scaled(180.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .when(self.form.kind.uses_predicate(), |element| {
                        element.child(field(
                            "lance.management.expected_count_label",
                            Input::new(&self.expected_count_input)
                                .w(px(Theme::scaled(150.0)))
                                .disabled(busy)
                                .into_any_element(),
                        ))
                    }),
            );
        if self.form.kind.uses_predicate() {
            form = form.child(field(
                "lance.management.predicate_label",
                Textarea::new(&self.predicate_input)
                    .disabled(busy)
                    .into_any_element(),
            ));
        }
        if self.form.kind == MutationFormKind::Update {
            form = form.child(field(
                "lance.management.assignments_label",
                Textarea::new(&self.assignments_input)
                    .disabled(busy)
                    .into_any_element(),
            ));
        }
        if self.form.kind.needs_import_batches() {
            let prepared = self.prepared_import.as_ref();
            form = form.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        div()
                            .text_size(px(Theme::font_size_ratio(0.85)))
                            .text_color(Theme::text_dim())
                            .child(if let Some(prepared) = prepared {
                                crate::localization::format(
                                    "lance.management.prepared_append_summary",
                                    &[
                                        (
                                            "accepted_count",
                                            &crate::localization::count(prepared.accepted_rows),
                                        ),
                                        (
                                            "rejected_count",
                                            &crate::localization::count(prepared.rejected_rows),
                                        ),
                                    ],
                                )
                            } else {
                                crate::localization::text("lance.management.append_import_required")
                            }),
                    )
                    .child(
                        Button::new("lance-append-open-import")
                            .label(crate::localization::text(
                                "lance.management.review_import_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_section(ManagementSection::Import, cx);
                            })),
                    ),
            );
        }
        if let Some(evolution) = self.render_evolution_form(busy, cx) {
            form = form.child(evolution);
        }
        let preview_action = if self.preview_operation.is_active() {
            Button::new("lance-cancel-mutation-preview")
                .disabled_why(reason(
                    self.preview_operation.phase() == OperationPhase::CancelRequested,
                    "lance.disabled_reason.cancelling",
                ))
                .label(crate::localization::text(
                    "lance.management.cancel_preview_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.preview_operation.cancel();
                    cx.notify();
                }))
        } else {
            Button::new("lance-preview-mutation")
                .primary()
                .disabled_why(
                    reason(busy, "lance.disabled_reason.busy")
                        .or_else(|| {
                            reason(
                                append_missing,
                                "lance.disabled_reason.mutation_needs_batches",
                            )
                        })
                        .or_else(|| {
                            reason(
                                self.review.status() == Some(ReviewStatus::OutcomeUnknown),
                                "lance.disabled_reason.mutation_outcome_unknown",
                            )
                        }),
                )
                .label(crate::localization::text("lance.management.preview_button"))
                .on_click(cx.listener(|this, _, _, cx| this.preview_mutation(cx)))
        };
        form = form.when(self.form.kind != MutationFormKind::RenameTable, |form| {
            form.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(preview_action)
                    .when(self.preview_operation.is_active(), |element| {
                        element.child(div().text_color(Theme::text_dim()).child(
                            crate::localization::text(
                                if self.preview_operation.phase() == OperationPhase::CancelRequested
                                {
                                    "lance.management.preview_cancelling"
                                } else {
                                    "lance.management.preview_loading"
                                },
                            ),
                        ))
                    }),
            )
        });

        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .pb(px(Theme::scaled(12.0)));
        if let Some(error) = &self.mutation_error {
            body = body.child(self.render_error(error, ManagementSection::Mutation, cx));
        }
        if let Some(preview) = &self.mutation_preview {
            let status = self.review.status();
            body = body
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(3.0)))
                        .child(if preview.affected_rows == 1 {
                            crate::localization::format(
                                "lance.management.preview_summary_one",
                                &[("version", &preview.observed_head_version.to_string())],
                            )
                        } else {
                            crate::localization::format(
                                "lance.management.preview_summary",
                                &[
                                    (
                                        "affected_count",
                                        &crate::localization::count(preview.affected_rows),
                                    ),
                                    ("version", &preview.observed_head_version.to_string()),
                                ],
                            )
                        })
                        .when(preview.samples.truncated, |element| {
                            element.child(
                                div()
                                    .text_color(Theme::warning())
                                    .text_size(px(Theme::font_size_ratio(0.82)))
                                    .child(crate::localization::format(
                                        "lance.management.preview_truncated",
                                        &[("sample_limit", &MUTATION_SAMPLE_LIMIT.to_string())],
                                    )),
                            )
                        })
                        .children(status.filter(|status| *status != ReviewStatus::Fresh).map(
                            |status| {
                                div()
                                    .text_color(if status == ReviewStatus::Fresh {
                                        Theme::text_dim()
                                    } else {
                                        Theme::warning()
                                    })
                                    .child(review_status_text(status))
                                    .into_any_element()
                            },
                        )),
                )
                .children(Self::render_preview_details(preview))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(Theme::scaled(8.0)))
                        .h(px(Theme::scaled(210.0)))
                        .child(grid_pane(
                            "lance.management.before_preview_label",
                            self.before_grid.as_ref(),
                            "lance.management.no_before_rows",
                            cx,
                        ))
                        .child(grid_pane(
                            "lance.management.after_preview_label",
                            self.after_grid.as_ref(),
                            "lance.management.no_after_rows",
                            cx,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(Theme::scaled(6.0)))
                        .border_t_1()
                        .border_color(Theme::border())
                        .pt(px(Theme::scaled(8.0)))
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(Theme::scaled(2.0)))
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.8)))
                                        .text_color(Theme::text_dim())
                                        .child(crate::localization::format(
                                            "lance.management.confirm_rows_label",
                                            &[(
                                                "row_count",
                                                &crate::localization::count(preview.affected_rows),
                                            )],
                                        )),
                                )
                                .child(natural_width(
                                    Input::new(&self.confirmation_input)
                                        .w(px(Theme::scaled(220.0)))
                                        .disabled(busy || status != Some(ReviewStatus::Fresh)),
                                )),
                        )
                        .children(self.render_table_name_confirmation(
                            !busy && status == Some(ReviewStatus::Fresh),
                        ))
                        .child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.82)))
                                .text_color(Theme::text_dim())
                                .child(crate::localization::text(
                                    "lance.management.commit_consequence_note",
                                )),
                        )
                        .child(natural_width(if self.commit_operation.is_active() {
                            Button::new("lance-cancel-commit")
                                .disabled_why(reason(
                                    self.commit_operation.phase()
                                        == OperationPhase::CancelRequested,
                                    "lance.disabled_reason.cancelling",
                                ))
                                .label(crate::localization::text(
                                    "lance.management.cancel_commit_button",
                                ))
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.commit_operation.cancel();
                                    cx.notify();
                                }))
                                .into_any_element()
                        } else {
                            // Disabled, and saying why, until the typed row
                            // count and any typed table name match.
                            let reason = match self.review.commit_block() {
                                Some(rejection) => Some(commit_rejection_text(&rejection)),
                                None => self
                                    .table_name_gate()
                                    .err()
                                    .map(|error| mutation_form_error_text(&error)),
                            };
                            let enabled = reason.is_none();
                            disabled_because(
                                danger_style(
                                    Button::new("lance-commit-mutation")
                                        .label(crate::localization::text(
                                            "lance.management.commit_once_button",
                                        ))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.commit_mutation(cx)),
                                        ),
                                    enabled,
                                ),
                                reason,
                            )
                            .into_any_element()
                        }))
                        .when(self.commit_operation.is_active(), |element| {
                            element.child(div().text_color(Theme::text_dim()).child(
                                crate::localization::text(
                                    if self.commit_operation.phase()
                                        == OperationPhase::CancelRequested
                                    {
                                        "lance.management.commit_cancelling"
                                    } else {
                                        "lance.management.commit_running"
                                    },
                                ),
                            ))
                        }),
                );
        } else if !self.preview_operation.is_active()
            && self.receipt.is_none()
            && self.form.kind != MutationFormKind::RenameTable
        {
            body = body.child(empty_text("lance.management.preview_empty"));
        }
        if let Some(receipt) = &self.receipt {
            body = body.child(crate::lance::view_support::receipt_lines(
                commit_receipt_text(receipt),
                [crate::localization::format(
                    "lance.management.receipt_hash",
                    &[("operation_hash", &receipt.operation_hash)],
                )],
            ));
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(form)
            .child(body)
            .into_any_element()
    }
}

/// The commit's success line, as shown and as announced.
pub(super) fn commit_receipt_text(receipt: &CommitReceipt) -> String {
    if receipt.affected_rows == 1 {
        crate::localization::format(
            "lance.management.commit_receipt_one",
            &[
                ("old_version", &receipt.old_version.to_string()),
                ("new_version", &receipt.new_version.to_string()),
            ],
        )
    } else {
        crate::localization::format(
            "lance.management.commit_receipt",
            &[
                ("old_version", &receipt.old_version.to_string()),
                ("new_version", &receipt.new_version.to_string()),
                (
                    "affected_count",
                    &crate::localization::count(receipt.affected_rows),
                ),
            ],
        )
    }
}

impl LanceManagementView {
    /// Announces each finished commit and export once, in the words the
    /// panel shows. Nothing is final while the operation still runs.
    pub(super) fn announce_outcomes(&self) {
        let commit = if self.commit_operation.is_active() || self.preview_operation.is_active() {
            None
        } else {
            self.receipt
                .as_ref()
                .map(commit_receipt_text)
                .or_else(|| self.mutation_error.as_ref().map(management_error_message))
        };
        let export = if self.export_operation.is_active() {
            None
        } else {
            self.export_receipt
                .as_ref()
                .map(super::render_transfer::export_receipt_text)
                .or_else(|| self.export_error.as_ref().map(management_error_message))
        };
        self.announcer.observe("commit", commit.as_deref());
        self.announcer.observe("export", export.as_deref());
    }
}
