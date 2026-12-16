//! The import and export tabs.

use super::transfer_model::ImportSourceKind;
use super::*;
use crate::lance::view_support::natural_width;
use crate::lance::view_support::{DisabledWhy as _, reason};

impl LanceManagementView {
    pub(super) fn render_import(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.import_operation.is_active() || self.prepare_operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(self.render_import_source(busy))
            .when(
                self.sources.import_source_kind == ImportSourceKind::File,
                |element| {
                    element.child(
                        div()
                            .flex()
                            .flex_row()
                            .flex_wrap()
                            .items_end()
                            .gap(px(Theme::scaled(8.0)))
                            .child(field(
                                "lance.import.source_label",
                                Input::new(&self.import_source_input)
                                    .w(px(Theme::scaled(360.0)))
                                    .disabled(busy)
                                    .into_any_element(),
                            ))
                            .child(beside_inputs(
                                Button::new("lance-import-browse")
                                    .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                                    .label(crate::localization::text("lance.import.browse_button"))
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.choose_import_source(cx)),
                                    ),
                            ))
                            .child(field(
                                "lance.import.format_label",
                                Select::new(&self.import_format_select)
                                    .w(px(Theme::scaled(130.0)))
                                    .disabled(busy)
                                    .into_any_element(),
                            )),
                    )
                },
            )
            .child(field(
                "lance.import.mapping_label",
                Textarea::new(&self.import_mapping_input)
                    .disabled(busy)
                    .into_any_element(),
            ))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.82)))
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text("lance.import.mapping_help")),
            )
            .child(note_text("lance.import.mapping_nested_help"))
            .child(natural_width(if self.import_operation.is_active() {
                Button::new("lance-cancel-import-review")
                    .disabled_why(reason(
                        self.import_operation.phase() == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text(
                        "lance.import.cancel_review_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.import_operation.cancel();
                        cx.notify();
                    }))
            } else {
                Button::new("lance-review-import")
                    .primary()
                    .disabled_why(reason(
                        self.prepare_operation.is_active(),
                        "lance.disabled_reason.busy",
                    ))
                    .label(crate::localization::text("lance.import.review_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.review_import(cx)))
            }));
        if self.import_operation.is_active() {
            body = body.child(transfer_progress_note(
                &self.import_operation,
                &self.import_progress,
                "lance.import.review_cancelling",
                "lance.import.review_loading",
            ));
        }
        if self.prepare_operation.is_active() {
            body = body.child(note_text(
                if self.prepare_operation.phase() == OperationPhase::CancelRequested {
                    "lance.import.prepare_cancelling"
                } else {
                    "lance.import.prepare_loading"
                },
            ));
        }
        if let Some(error) = &self.import_error {
            body = body.child(self.render_error(error, ManagementSection::Import, cx));
        }
        if let Some(review) = &self.import_review {
            body = body
                .child(import_review_summary(review))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(Theme::scaled(8.0)))
                        .h(px(Theme::scaled(160.0)))
                        .child(grid_pane(
                            "lance.import.source_schema_label",
                            self.import_source_grid.as_ref(),
                            "lance.import.source_schema_empty",
                            cx,
                        ))
                        .child(grid_pane(
                            "lance.import.target_schema_label",
                            self.import_target_grid.as_ref(),
                            "lance.import.target_schema_empty",
                            cx,
                        )),
                )
                .child(grid_pane(
                    "lance.import.reviewed_mapping_label",
                    self.import_mapping_grid.as_ref(),
                    "lance.import.mapping_empty",
                    cx,
                ))
                .when(review.lossy_csv, |element| {
                    element
                        .child(warning_text(crate::localization::text(
                            "lance.import.lossy_csv_warning",
                        )))
                        .child(
                            Checkbox::new("lance-import-accept-lossy")
                                .label(crate::localization::text(
                                    "lance.import.accept_lossy_csv_checkbox",
                                ))
                                .checked(self.accept_lossy_csv)
                                .disabled(busy)
                                .on_click(cx.listener(|this, accepted: &bool, _window, cx| {
                                    this.accept_lossy_csv = *accepted;
                                    this.validation = None;
                                    cx.notify();
                                })),
                        )
                })
                .when(
                    review.rejected_rows.is_some_and(|count| count > 0)
                        || !review.rejects.is_empty(),
                    |element| {
                        element
                            .child(warning_text(if review.rejected_rows == Some(1) {
                                crate::localization::text("lance.import.reject_warning_one")
                            } else if let Some(count) = review.rejected_rows {
                                crate::localization::format(
                                    "lance.import.reject_warning",
                                    &[("reject_count", &crate::localization::count(count))],
                                )
                            } else {
                                crate::localization::text("lance.import.reject_warning_unavailable")
                            }))
                            .child(
                                Checkbox::new("lance-import-accept-rejects")
                                    .label(crate::localization::text(
                                        "lance.import.accept_rejects_checkbox",
                                    ))
                                    .checked(self.accept_rejects)
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, accepted: &bool, _window, cx| {
                                        this.accept_rejects = *accepted;
                                        this.validation = None;
                                        cx.notify();
                                    })),
                            )
                    },
                )
                .child(grid_pane(
                    "lance.import.reject_report_label",
                    self.import_reject_grid.as_ref(),
                    "lance.import.no_rejects",
                    cx,
                ))
                .child(if self.prepare_operation.is_active() {
                    Button::new("lance-cancel-import-prepare")
                        .disabled_why(reason(
                            self.prepare_operation.phase() == OperationPhase::CancelRequested,
                            "lance.disabled_reason.cancelling",
                        ))
                        .label(crate::localization::text(
                            "lance.import.cancel_prepare_button",
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.prepare_operation.cancel();
                            cx.notify();
                        }))
                } else {
                    Button::new("lance-prepare-import")
                        .primary()
                        .disabled_why(reason(
                            self.import_operation.is_active(),
                            "lance.disabled_reason.busy",
                        ))
                        .label(crate::localization::text("lance.import.prepare_button"))
                        .on_click(cx.listener(|this, _, _, cx| this.prepare_import(cx)))
                });
        } else if !self.import_operation.is_active() && self.import_error.is_none() {
            body = body.child(empty_text("lance.import.review_empty"));
        }
        if let Some(prepared) = &self.prepared_import {
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        div()
                            .text_color(Theme::success())
                            .child(crate::localization::format(
                                "lance.import.prepare_receipt",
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
                            )),
                    )
                    .child(
                        Button::new("lance-show-prepared-append")
                            .primary()
                            .label(crate::localization::text(
                                "lance.import.review_append_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.show_prepared_append(cx))),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_export(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.export_operation.is_active();
        let version = self.checkout_version.map_or_else(
            || crate::localization::text("lance.export.current_head"),
            |version| {
                crate::localization::format(
                    "lance.export.selected_version",
                    &[("version", &version.to_string())],
                )
            },
        );
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .px(px(Theme::scaled(12.0)))
            .py(px(Theme::scaled(8.0)))
            .child(note(version))
            .child(self.render_export_scope(busy))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_end()
                    .gap(px(Theme::scaled(8.0)))
                    .child(field(
                        "lance.export.destination_label",
                        Input::new(&self.export_destination_input)
                            .w(px(Theme::scaled(380.0)))
                            .disabled(busy)
                            .into_any_element(),
                    ))
                    .child(beside_inputs(
                        Button::new("lance-export-browse")
                            .disabled_why(reason(busy, "lance.disabled_reason.busy"))
                            .label(crate::localization::text("lance.export.browse_button"))
                            .on_click(
                                cx.listener(|this, _, _, cx| this.choose_export_destination(cx)),
                            ),
                    ))
                    .child(field(
                        "lance.export.format_label",
                        Select::new(&self.export_format_select)
                            .w(px(Theme::scaled(130.0)))
                            .disabled(busy)
                            .into_any_element(),
                    )),
            )
            .child(note_text("lance.export.overwrite_refused_note"))
            // The warning comes and goes with the format; its slot stays,
            // so the controls below don't jump when the format changes.
            .child(status_slot((self.export_format == ExportFormat::Csv).then(
                || {
                    warning_text(crate::localization::text(
                        "lance.export.csv_lossy_before_warning",
                    ))
                },
            )))
            // Only a query or rows handed over from search results can carry
            // search scores; a whole-table or filtered scan has none.
            .when(self.export_scope_has_scores(), |panel| {
                panel.child(
                    Checkbox::new("lance-export-include-scores")
                        .label(crate::localization::text(
                            "lance.export.include_scores_checkbox",
                        ))
                        .checked(self.export_include_scores)
                        .disabled(busy)
                        .on_click(cx.listener(|this, checked: &bool, _window, cx| {
                            this.export_include_scores = *checked;
                            this.export_receipt = None;
                            cx.notify();
                        })),
                )
            })
            .child(natural_width(if busy {
                Button::new("lance-cancel-export")
                    .disabled_why(reason(
                        self.export_operation.phase() == OperationPhase::CancelRequested,
                        "lance.disabled_reason.cancelling",
                    ))
                    .label(crate::localization::text("lance.export.cancel_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.export_operation.cancel();
                        cx.notify();
                    }))
            } else {
                Button::new("lance-run-export")
                    .primary()
                    .label(crate::localization::text("lance.export.run_button"))
                    .on_click(cx.listener(|this, _, _, cx| this.export(cx)))
            }));
        if busy {
            body = body.child(transfer_progress_note(
                &self.export_operation,
                &self.export_progress,
                "lance.export.cancelling",
                "lance.export.loading",
            ));
        }
        if let Some(error) = &self.export_error {
            body = body.child(self.render_error(error, ManagementSection::Export, cx));
        }
        if let Some(receipt) = &self.export_receipt {
            // The CSV caveat was stated before the export; the receipt only
            // adds what the writer reported, and the success line comes last.
            for warning in &receipt.warnings {
                body = body.child(warning_text(warning.clone()));
            }
            if !receipt.omitted_columns.is_empty() {
                body = body.child(note(crate::localization::format(
                    "lance.export.omitted_columns",
                    &[("columns", &receipt.omitted_columns.join(", "))],
                )));
            }
            let destination = receipt.destination.clone();
            body = body.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(px(Theme::scaled(8.0)))
                    .child(
                        div()
                            .text_color(Theme::success())
                            .child(export_receipt_text(receipt)),
                    )
                    .child(
                        Button::new("lance-export-reveal")
                            .label(crate::localization::text("lance.export.reveal_button"))
                            .on_click(move |_, _, _| {
                                crate::reveal_path::reveal_file(&destination);
                            }),
                    ),
            );
        }
        if !busy && self.export_receipt.is_none() && self.export_error.is_none() {
            body = body.child(empty_text("lance.export.empty"));
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .child(body)
            .into_any_element()
    }
}

/// Progress line for an active Lance import review or export, showing live
/// rows/batches/bytes once the backend reports them.
fn transfer_progress_note(
    operation: &OperationState,
    progress: &TransferProgressCell,
    cancelling_key: &'static str,
    loading_key: &'static str,
) -> AnyElement {
    if operation.phase() == OperationPhase::CancelRequested {
        return note_text(cancelling_key);
    }
    let latest = progress.lock().ok().and_then(|slot| *slot);
    match latest {
        Some(progress) => {
            let phase_key = match progress.phase {
                sqlly_lance::transfer::TransferPhase::Inspect => "lance.io.phase_inspect",
                sqlly_lance::transfer::TransferPhase::Import => "lance.io.phase_import",
                sqlly_lance::transfer::TransferPhase::Export => "lance.io.phase_export",
                sqlly_lance::transfer::TransferPhase::Convert => "lance.io.phase_convert",
                sqlly_lance::transfer::TransferPhase::Validate => "lance.io.phase_validate",
            };
            note(crate::localization::format(
                "lance.io.progress",
                &[
                    ("phase", &crate::localization::text(phase_key)),
                    ("rows", &crate::localization::count(progress.rows)),
                    ("batches", &crate::localization::count(progress.batches)),
                    ("bytes", &crate::localization::count(progress.bytes)),
                ],
            ))
        }
        None => note_text(loading_key),
    }
}

/// The export's success line, as shown and as announced.
pub(super) fn export_receipt_text(receipt: &ExportReceipt) -> String {
    crate::localization::format(
        "lance.export.receipt",
        &[
            (
                "row_count",
                &crate::localization::count(receipt.rows_written),
            ),
            ("version", &receipt.resolved_version.to_string()),
            ("destination", &receipt.destination.display().to_string()),
        ],
    )
}
