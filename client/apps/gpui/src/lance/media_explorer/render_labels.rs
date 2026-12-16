//! The label-correction and reusable-filter sections of the review tab.

use crate::lance::view_support::DisabledEdge as _;
use crate::lance::view_support::{DisabledWhy as _, reason};
use crate::lance::view_support::{
    action_with_reason, danger_action, disabled_because, natural_width,
};
use gpui_component::checkbox::Checkbox;

use super::corrections::{LABEL_SAMPLE_LIMIT, LabelIssue};
use super::label_model::{CorrectionIssue, FilterExportIssue, LabelWriteBlock, write_block};
use super::*;
use crate::lance::management_model::{CommitRejection, PreviewGate, ReviewStatus};

/// Most selected ids listed inline; the rest are counted.
const LISTED_IDS: usize = 12;

pub(super) fn write_block_text(block: LabelWriteBlock) -> String {
    match block {
        LabelWriteBlock::CloudReadOnly => text("lance.media.labels.block_cloud"),
        LabelWriteBlock::Gate(PreviewGate::ProfileReadOnly) => {
            text("lance.media.labels.block_profile_read_only")
        }
        LabelWriteBlock::Gate(PreviewGate::RuntimeReadOnly) => {
            text("lance.media.labels.block_runtime_read_only")
        }
        LabelWriteBlock::Gate(PreviewGate::HistoricalCheckout(version)) => {
            crate::localization::format(
                "lance.media.labels.block_historical",
                &[("version", &version.to_string())],
            )
        }
        LabelWriteBlock::Gate(PreviewGate::PanelWriteLocked) => {
            text("lance.media.labels.block_locked")
        }
    }
}

pub(super) fn label_issue_text(issue: &LabelIssue) -> String {
    match issue {
        LabelIssue::Correction(CorrectionIssue::Blocked(block)) => write_block_text(*block),
        LabelIssue::Correction(CorrectionIssue::GalleryRequired) => {
            text("lance.media.labels.issue_gallery_required")
        }
        LabelIssue::Correction(CorrectionIssue::NoSelection) => {
            text("lance.media.labels.issue_no_selection")
        }
        LabelIssue::Correction(CorrectionIssue::TooManySelected) => crate::localization::format(
            "lance.media.labels.issue_too_many",
            &[(
                "max",
                &sqlly_services::media_lab::MAX_LABEL_CORRECTION_IDS.to_string(),
            )],
        ),
        LabelIssue::Correction(CorrectionIssue::IdColumnRequired) => {
            text("lance.media.labels.issue_id_column")
        }
        LabelIssue::Correction(CorrectionIssue::LabelColumnRequired) => {
            text("lance.media.labels.issue_label_column")
        }
        LabelIssue::Correction(CorrectionIssue::LabelRequired) => {
            text("lance.media.labels.issue_label_required")
        }
        LabelIssue::Correction(CorrectionIssue::InvalidIds(error)) => crate::localization::format(
            "lance.media.labels.issue_invalid_ids",
            &[("error", error.as_str())],
        ),
        LabelIssue::Commit(CommitRejection::Permission(gate)) => {
            write_block_text(LabelWriteBlock::Gate(*gate))
        }
        LabelIssue::Commit(CommitRejection::PreviewRequired) => {
            text("lance.media.labels.reject_preview_required")
        }
        LabelIssue::Commit(CommitRejection::StalePreview) => {
            text("lance.media.labels.reject_stale")
        }
        LabelIssue::Commit(CommitRejection::CommitAlreadyRunning) => {
            text("lance.media.labels.reject_running")
        }
        LabelIssue::Commit(CommitRejection::ConfirmationHashRequired) => {
            text("lance.media.labels.reject_hash_required")
        }
        LabelIssue::Commit(CommitRejection::ConfirmationHashMismatch) => {
            text("lance.media.labels.reject_hash_mismatch")
        }
        LabelIssue::Commit(CommitRejection::OneTimeApprovalRequired) => {
            text("lance.media.labels.reject_one_time")
        }
        LabelIssue::Export(FilterExportIssue::GalleryRequired) => {
            text("lance.media.labels.export_gallery_required")
        }
        LabelIssue::Export(FilterExportIssue::IdColumnRequired) => {
            text("lance.media.labels.export_id_column")
        }
        LabelIssue::Export(FilterExportIssue::InvalidIds(error)) => crate::localization::format(
            "lance.media.labels.export_invalid_ids",
            &[("error", error.as_str())],
        ),
    }
}

fn review_status_text(status: ReviewStatus) -> String {
    text(match status {
        ReviewStatus::Fresh => "lance.media.labels.status_fresh",
        ReviewStatus::CommitInFlight => "lance.media.labels.status_committing",
        ReviewStatus::Stale => "lance.media.labels.status_stale",
        ReviewStatus::Consumed => "lance.media.labels.status_consumed",
        ReviewStatus::OutcomeUnknown => "lance.media.labels.status_outcome_unknown",
    })
}

fn row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(px(Theme::scaled(8.0)))
}

impl MediaExplorerView {
    pub(super) fn render_label_correction(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let labels = &self.labels;
        let committing = labels.commit_operation.is_active();
        let previewing = labels.preview_operation.is_active();
        let block = write_block(labels.cloud, &labels.guard);
        let context_block = block.filter(|block| block.is_context());
        let status = self.label_review_status();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(7.0)))
            .border_t_1()
            .border_color(Theme::border())
            .pt(px(Theme::scaled(8.0)))
            .child(section_label("lance.media.labels.title"))
            .child(note_text("lance.media.labels.note"))
            .child(match block {
                Some(block) => warning_text(write_block_text(block)),
                None => note_text("lance.media.labels.writes_enabled"),
            })
            .child(
                // The theme's disabled checkbox is hard to tell from an
                // enabled one; when the connection itself forbids writes the
                // whole control is dimmed, with the reason in the line above.
                div()
                    .when(context_block.is_some(), |element| element.opacity(0.5))
                    .child(
                        Checkbox::new("media-label-enable-writes")
                            .label(text("lance.media.labels.enable_writes_checkbox"))
                            .checked(labels.guard.panel_write_enabled())
                            .disabled(context_block.is_some() || committing)
                            .on_click(cx.listener(|this, enabled: &bool, _window, cx| {
                                this.set_label_writes_enabled(*enabled, cx);
                            })),
                    ),
            )
            .child(
                row()
                    .child({
                        let button = Button::new("media-label-add-selected")
                            .disabled_edged(
                                context_block.is_some() || self.review_grid.is_none() || committing,
                            )
                            .label(text("lance.media.labels.add_selected_button"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.add_selected_to_correction(cx)),
                            );
                        match context_block {
                            Some(block) => button.tooltip(write_block_text(block)),
                            None => button,
                        }
                    })
                    .child(
                        Button::new("media-label-clear-selection")
                            .disabled_edged(labels.selection.is_empty() || committing)
                            .label(text("lance.media.labels.clear_selection_button"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.clear_correction_selection(cx)),
                            ),
                    ),
            );
        body = body.child(if labels.selection.is_empty() {
            note_text("lance.media.labels.no_selection")
        } else {
            let ids = labels.selection.ids();
            let mut listed = ids
                .iter()
                .take(LISTED_IDS)
                .cloned()
                .collect::<Vec<_>>()
                .join(", ");
            if ids.len() > LISTED_IDS {
                listed.push_str(", …");
            }
            muted(crate::localization::format(
                "lance.media.labels.selection_summary",
                &[
                    ("count", &crate::localization::count(ids.len())),
                    ("ids", &listed),
                ],
            ))
        });
        if let Some(key) = labels.selection_note {
            body = body.child(warning_text(text(key)));
        }
        body = body.child(
            row()
                .child(field(
                    "lance.media.labels.label_column_label",
                    Select::new(&labels.label_column_select)
                        .disabled(committing)
                        .into_any_element(),
                ))
                .child(field(
                    "lance.media.labels.new_label_label",
                    Input::new(&labels.new_label_input)
                        .w(px(Theme::scaled(220.0)))
                        .disabled(committing)
                        .into_any_element(),
                )),
        );
        body = body.child(natural_width(if previewing {
            Button::new("media-label-cancel-preview")
                .disabled_why(reason(
                    labels.preview_operation.phase() == OperationPhase::CancelRequested,
                    "lance.disabled_reason.cancelling",
                ))
                .label(text("lance.media.labels.cancel_preview_button"))
                .on_click(cx.listener(|this, _, _, cx| {
                    this.labels.preview_operation.cancel();
                    cx.notify();
                }))
                .into_any_element()
        } else {
            // The write block itself is already stated above the form.
            let reason = (block.is_none() && labels.selection.is_empty())
                .then(|| label_issue_text(&LabelIssue::Correction(CorrectionIssue::NoSelection)));
            action_with_reason(
                disabled_because(
                    Button::new("media-label-preview")
                        .primary()
                        .disabled_edged(block.is_some() || committing)
                        .label(text("lance.media.labels.preview_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.preview_label_correction(cx))),
                    reason.clone(),
                ),
                reason,
            )
        }));
        if previewing {
            body = body.child(note_text("lance.media.labels.previewing"));
        }
        if let Some(issue) = &labels.issue {
            body = body.child(warning_text(label_issue_text(issue)));
        }
        if let Some(error) = &labels.error {
            body = body.child(error_text(management_error_message(error)));
        }
        if let Some(preview) = &labels.preview {
            let gallery_version = self
                .gallery
                .as_ref()
                .map(|gallery| gallery.resolved_version);
            body = body
                .child(if preview.affected_rows == 1 {
                    crate::localization::format(
                        "lance.media.labels.preview_summary_one",
                        &[("version", &preview.observed_head_version.to_string())],
                    )
                } else {
                    crate::localization::format(
                        "lance.media.labels.preview_summary",
                        &[
                            (
                                "row_count",
                                &crate::localization::count(preview.affected_rows),
                            ),
                            ("version", &preview.observed_head_version.to_string()),
                        ],
                    )
                })
                .children(
                    status
                        .filter(|status| *status != ReviewStatus::Fresh)
                        .map(|status| note(review_status_text(status))),
                )
                .when(preview.samples.truncated, |element| {
                    element.child(warning_text(crate::localization::format(
                        "lance.media.labels.sample_truncated",
                        &[("sample_limit", &LABEL_SAMPLE_LIMIT.to_string())],
                    )))
                })
                .when(
                    gallery_version.is_some_and(|version| version != preview.observed_head_version),
                    |element| {
                        element.child(warning_text(crate::localization::format(
                            "lance.media.labels.head_moved",
                            &[
                                (
                                    "gallery_version",
                                    &gallery_version.unwrap_or_default().to_string(),
                                ),
                                ("head_version", &preview.observed_head_version.to_string()),
                            ],
                        )))
                    },
                )
                .child(resizable_pane(
                    "lance.media.labels.preview_label",
                    labels.preview_grid.as_ref(),
                    "lance.media.labels.no_preview_rows",
                    200.0,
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
                                    "lance.media.labels.confirm_rows_label",
                                    &[(
                                        "row_count",
                                        &crate::localization::count(preview.affected_rows),
                                    )],
                                )),
                        )
                        .child(natural_width(
                            Input::new(&labels.confirmation_input)
                                .w(px(Theme::scaled(220.0)))
                                .disabled(committing || status != Some(ReviewStatus::Fresh)),
                        )),
                )
                .child(natural_width(if committing {
                    Button::new("media-label-cancel-commit")
                        .disabled_why(reason(
                            labels.commit_operation.phase() == OperationPhase::CancelRequested,
                            "lance.disabled_reason.cancelling",
                        ))
                        .label(text("lance.media.labels.cancel_commit_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.labels.commit_operation.cancel();
                            cx.notify();
                        }))
                        .into_any_element()
                } else {
                    // Disabled, and saying why, until the typed row count
                    // matches this preview.
                    let reason = labels
                        .guard
                        .commit_block()
                        .map(|rejection| label_issue_text(&LabelIssue::Commit(rejection)));
                    danger_action(
                        Button::new("media-label-commit")
                            .label(text("lance.media.labels.commit_button"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.commit_label_correction(cx)),
                            ),
                        reason,
                    )
                }));
        }
        if committing {
            body = body.child(note_text("lance.media.labels.committing"));
        }
        if let Some(receipt) = &labels.receipt {
            let old_version = receipt.old_version.to_string();
            let new_version = receipt.new_version.to_string();
            body = body.child(status_line_text(if receipt.affected_rows == 1 {
                crate::localization::format(
                    "lance.media.labels.receipt_one",
                    &[("old_version", &old_version), ("new_version", &new_version)],
                )
            } else {
                crate::localization::format(
                    "lance.media.labels.receipt",
                    &[
                        (
                            "row_count",
                            &crate::localization::count(receipt.affected_rows),
                        ),
                        ("old_version", &old_version),
                        ("new_version", &new_version),
                    ],
                )
            }));
        }
        body.into_any_element()
    }

    pub(super) fn render_filter_export(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let labels = &self.labels;
        let exporting = labels.filter_export_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(7.0)))
            .border_t_1()
            .border_color(Theme::border())
            .pt(px(Theme::scaled(8.0)))
            .child(section_label("lance.media.labels.filter_title"))
            .child(note_text("lance.media.labels.filter_note"))
            .child(
                row()
                    .child(
                        Button::new("media-export-reusable-filter")
                            .disabled_why(
                                reason(
                                    self.gallery.is_none(),
                                    "lance.disabled_reason.media_needs_gallery",
                                )
                                .or_else(|| reason(exporting, "lance.disabled_reason.busy")),
                            )
                            .label(text("lance.media.labels.export_filter_button"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.export_reusable_filter(cx)),
                            ),
                    )
                    .child(
                        Button::new("media-copy-filter-where")
                            .disabled_why(reason(
                                self.gallery.is_none(),
                                "lance.disabled_reason.media_needs_gallery",
                            ))
                            .label(text("lance.media.labels.copy_where_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_filter_where(cx))),
                    ),
            );
        if exporting {
            body = body.child(note_text("lance.media.labels.filter_exporting"));
        }
        if let Some(path) = &labels.filter_export_path {
            body = body.child(status_line_text(crate::localization::format(
                "lance.media.labels.filter_exported",
                &[("path", path.as_str())],
            )));
        }
        if let Some(error) = &labels.filter_export_error {
            body = body.child(error_text(management_error_message(error)));
        }
        body.into_any_element()
    }
}

fn status_line_text(body: String) -> AnyElement {
    div()
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::success())
        .child(body)
        .into_any_element()
}
