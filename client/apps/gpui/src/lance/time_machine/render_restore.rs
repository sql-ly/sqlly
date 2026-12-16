//! The restore section: rehearsal results, approval and commit.

use super::*;
use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::{DisabledWhy as _, reason};

impl LanceTimeMachineView {
    pub(super) fn render_restore(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.comparison_predates_restore
            && let Some(receipt) = self.receipt.as_ref()
        {
            return self.render_restored(receipt, cx);
        }
        let busy = self.restore_commit_operation.is_active();
        let target_version = self.model.restore_target().map_or_else(
            || crate::localization::text("lance.time_machine.version_unavailable"),
            |version| version.to_string(),
        );
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(7.0)))
            // Before a rehearsal the heading names the target ("Restore to:
            // version 22"), so "Restore" is not said twice; afterwards the
            // rehearsal summary names it under the plain heading.
            .child(match self.restore_preview {
                None => restore_heading(crate::localization::format(
                    "lance.time_machine.restore_target_summary",
                    &[("version", &target_version)],
                )),
                Some(_) => restore_title(),
            });
        if let Some(error) = &self.restore_error {
            body = body.child(self.render_error(error, RetryAction::RestorePreview, cx));
        }
        body = match self.restore_preview.as_ref() {
            Some(preview) => self.render_rehearsal(body, preview, &target_version, busy, cx),
            None => self.render_restore_setup(body, busy, cx),
        };
        if self.restore_preview_operation.is_active() {
            body = body.child(note_text(
                if self.restore_preview_operation.phase() == OperationPhase::CancelRequested {
                    "lance.time_machine.rehearsal_cancelling"
                } else {
                    "lance.time_machine.rehearsal_loading"
                },
            ));
        }
        if busy {
            body = body.child(note_text(
                if self.restore_commit_operation.phase() == OperationPhase::CancelRequested {
                    "lance.time_machine.restore_cancelling"
                } else {
                    "lance.time_machine.restore_running"
                },
            ));
        }
        // The receipt is the last thing in the section, under everything that
        // led to it.
        if let Some(receipt) = &self.receipt {
            body = body.child(self.render_receipt(receipt));
        }
        body.into_any_element()
    }

    /// "About restoring": how a restore works, kept behind one disclosure
    /// so the lead line and its one caveat stay in view.
    fn render_restore_about(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut about =
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(2.0)))
                .child(disclosure_toggle(
                    "lance-time-restore-about",
                    "lance.time_machine.restore_about_toggle",
                    self.restore_about_open,
                    cx.listener(|this, _, _, cx| {
                        this.restore_about_open = !this.restore_about_open;
                        cx.notify();
                    }),
                ));
        if self.restore_about_open {
            about = about.child(note_text("lance.time_machine.restore_new_head_note"));
            if self.restore_preview.is_none() && self.refs.pre_restore_tag_enabled {
                about = about.child(note_text("lance.time_machine.refs.pre_restore_tag_note"));
            }
        }
        about.into_any_element()
    }

    /// Before a rehearsal: the pre-restore tag choice and the rehearse button.
    fn render_restore_setup(
        &self,
        body: gpui::Div,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let rehearsing = self.restore_preview_operation.is_active();
        let comparison_incomplete = self.model.comparison().is_some_and(|comparison| {
            matches!(
                comparison.completeness,
                ComparisonCompleteness::Partial { .. }
            )
        });
        let tagging = self.refs.pre_restore_tag_enabled;
        let tag = self.pre_restore_tag();
        let tag_label = match (&tag, self.model.head_version()) {
            (Ok(Some(name)), Some(head)) => crate::localization::format(
                "lance.time_machine.refs.pre_restore_tag_checkbox",
                &[("version", head.to_string()), ("name", name.clone())],
            ),
            _ => crate::localization::text("lance.time_machine.refs.pre_restore_tag_pending"),
        };
        let block = if comparison_incomplete {
            Some(time_validation_text(&TimeValidation::Restore(
                RestoreGate::CompleteComparisonRequired,
            )))
        } else if let Err(gate) = self.model.restore.preview_gate() {
            Some(
                crate::lance::view_support::cloud_gate_text(gate, self.profile.is_lance_remote())
                    .unwrap_or_else(|| time_preview_gate_text(gate)),
            )
        } else {
            tag.as_ref().err().map(|gate| self.refs_gate_message(gate))
        };
        let action = if rehearsing {
            Button::new("lance-cancel-rehearsal")
                .disabled_why(reason(
                    self.restore_preview_operation.phase() == OperationPhase::CancelRequested,
                    "lance.disabled_reason.cancelling",
                ))
                .label(crate::localization::text(
                    "lance.time_machine.cancel_rehearsal_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.restore_preview_operation.cancel();
                    cx.notify();
                }))
        } else {
            disabled_because(
                Button::new("lance-rehearse-restore")
                    .disabled_edged(busy)
                    .label(crate::localization::text(
                        "lance.time_machine.rehearse_restore_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.rehearse_restore(cx))),
                block.clone(),
            )
        };
        let body = body.child(self.render_restore_about(cx));
        body.child(
            Checkbox::new("lance-time-pre-restore-tag")
                .label(tag_label)
                .checked(tagging)
                .disabled(rehearsing || busy)
                .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                    this.refs.pre_restore_tag_enabled = *checked;
                    this.refs.validation = None;
                    cx.notify();
                })),
        )
        .children((!tagging).then(|| {
            warning_text(crate::localization::text(
                "lance.time_machine.restore_no_backup_note",
            ))
        }))
        .children(
            self.refs
                .validation
                .as_ref()
                .map(|gate| warning_text(self.refs_gate_message(gate))),
        )
        .child(action_with_reason(action, block.filter(|_| !rehearsing)))
    }

    /// After a rehearsal: what would change, the typed confirmation and the
    /// one-time restore.
    fn render_rehearsal(
        &self,
        body: gpui::Div,
        preview: &MutationPreview,
        target_version: &str,
        busy: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let status = self.model.restore.status();
        let delta = self.restore_delta.as_ref();
        let counts = delta.map(|delta| delta.counts).unwrap_or_default();
        let display_truncated = delta.is_some_and(|delta| {
            delta.cost.display_rows_truncated || delta.rows.len() > DIFF_DISPLAY_ROW_LIMIT
        });
        let block = self
            .model
            .restore_commit_block()
            .map(|rejection| time_commit_rejection_text(&rejection));
        let action = if busy {
            Button::new("lance-cancel-restore-commit")
                .disabled_why(reason(
                    self.restore_commit_operation.phase() == OperationPhase::CancelRequested,
                    "lance.disabled_reason.cancelling",
                ))
                .label(crate::localization::text(
                    "lance.time_machine.cancel_restore_button",
                ))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.restore_commit_operation.cancel();
                    cx.notify();
                }))
        } else {
            disabled_because(
                danger_style(
                    Button::new("lance-commit-restore")
                        .label(crate::localization::text(
                            "lance.time_machine.restore_once_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| this.commit_restore(cx))),
                    block.is_none(),
                ),
                block.clone(),
            )
        };
        body.child(
            div()
                .flex()
                .flex_col()
                .gap(px(Theme::scaled(3.0)))
                .child(format!(
                    "{} {}",
                    crate::localization::format(
                        "lance.time_machine.rehearsal_change_summary",
                        &[
                            ("version", &preview.observed_head_version.to_string()),
                            ("target_version", &target_version.to_string()),
                            ("added_count", &crate::localization::count(counts.added)),
                            ("removed_count", &crate::localization::count(counts.removed)),
                            ("changed_count", &crate::localization::count(counts.changed)),
                            (
                                "unchanged_count",
                                &crate::localization::count(counts.unchanged)
                            ),
                        ],
                    ),
                    crate::localization::format(
                        "lance.time_machine.rehearsal_row_total",
                        &[(
                            "row_count",
                            &crate::localization::count(preview.affected_rows)
                        )],
                    ),
                ))
                .children(
                    status
                        .filter(|status| *status != ReviewStatus::Fresh)
                        .map(|status| note(time_review_status_text(status))),
                ),
        )
        .children(self.refs.rehearsal_tag.as_ref().map(|tag| {
            note(crate::localization::format(
                "lance.time_machine.refs.rehearsal_tag",
                &[("name", tag.as_str())],
            ))
        }))
        .child(self.render_restore_about(cx))
        .when(display_truncated, |element| {
            element.child(warning_text(crate::localization::format(
                "lance.time_machine.rehearsal_truncated",
                &[("sample_limit", &DIFF_DISPLAY_ROW_LIMIT.to_string())],
            )))
        })
        .child(sized_grid_pane(
            "lance.time_machine.rehearsal_changes_label",
            self.restore_delta_grid.as_ref(),
            "lance.time_machine.rehearsal_no_changes",
            COMPARISON_GRID_MAX,
            cx,
        ))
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
                            "lance.time_machine.confirm_restore_version_label",
                            &[("version", target_version)],
                        )),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .gap(px(Theme::scaled(8.0)))
                        .child(
                            Input::new(&self.confirmation_input)
                                .w(px(Theme::scaled(220.0)))
                                .disabled(busy || status != Some(ReviewStatus::Fresh)),
                        )
                        .child(action_with_reason(action, block.filter(|_| !busy))),
                ),
        )
    }

    /// Announces a finished restore (or its failure) once, in the words the
    /// panel shows. Nothing is final while the rehearsal or commit runs.
    pub(super) fn announce_restore_outcome(&self) {
        let busy =
            self.restore_preview_operation.is_active() || self.restore_commit_operation.is_active();
        let outcome = self
            .receipt
            .as_ref()
            .map(restore_receipt_text)
            .or_else(|| self.restore_error.as_ref().map(time_machine_error_message))
            .filter(|_| !busy);
        self.announcer.observe("restore", outcome.as_deref());
    }

    /// Right after a restore: the receipt where the Restore once button
    /// was, and the one next step, comparing the restored version with the
    /// new head to verify them.
    fn render_restored(&self, receipt: &CommitReceipt, cx: &mut Context<Self>) -> AnyElement {
        let verify = receipt.restored_version.map(|restored| {
            let busy = self.compare_operation.is_active();
            Button::new("lance-time-verify-restore")
                .primary()
                .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                .label(verify_restore_label(restored, receipt.new_version))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.tab = TimeMachineTab::Diff;
                    this.compare(cx);
                }))
        });
        div()
            .id("lance-time-restored")
            .flex()
            .flex_col()
            .items_start()
            .gap(px(Theme::scaled(7.0)))
            .anchor_scroll(Some(self.receipt_anchor.clone()))
            .child(restore_title())
            .child(self.render_receipt(receipt))
            .children(verify)
            .into_any_element()
    }

    fn render_receipt(&self, receipt: &CommitReceipt) -> AnyElement {
        let hash = crate::localization::format(
            "lance.time_machine.restore_receipt_hash",
            &[("operation_hash", &receipt.operation_hash)],
        );
        let tag = self.refs.restored_tag.as_ref().map(|tag| {
            crate::localization::format(
                "lance.time_machine.refs.restore_receipt_tag",
                &[
                    ("name", tag.clone()),
                    ("version", receipt.old_version.to_string()),
                ],
            )
        });
        crate::lance::view_support::receipt_lines(
            restore_receipt_text(receipt),
            std::iter::once(hash).chain(tag),
        )
        .into_any_element()
    }
}

/// The restore's success line, as shown and as announced.
/// "Verify: compare 22 with 24", on the Restore tab's receipt and above the
/// pre-restore result on Diff.
pub(super) fn verify_restore_label(restored: u64, new_version: u64) -> String {
    crate::localization::format(
        "lance.time_machine.verify_restore_button",
        &[
            ("restored_version", restored.to_string()),
            ("new_version", new_version.to_string()),
        ],
    )
}

fn restore_receipt_text(receipt: &CommitReceipt) -> String {
    crate::localization::format(
        "lance.time_machine.restore_receipt",
        &[
            (
                "restored_version",
                &receipt.restored_version.map_or_else(
                    || crate::localization::text("lance.time_machine.version_unavailable"),
                    |version| version.to_string(),
                ),
            ),
            ("new_version", &receipt.new_version.to_string()),
        ],
    )
}

/// The Restore section's heading, before and after a restore.
fn restore_title() -> gpui::Div {
    restore_heading(crate::localization::text(
        "lance.time_machine.restore_title",
    ))
}

fn restore_heading(text: String) -> gpui::Div {
    div().text_size(px(Theme::font_size())).child(text)
}
