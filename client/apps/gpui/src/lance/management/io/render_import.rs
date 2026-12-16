//! Chunked import, its recovery list, and transfer code export.

use crate::lance::view_support::natural_width;
use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::{AnyElement, Context, ParentElement, Styled, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use sqlly_lance::transfer::{
    ChunkedImportReport, ChunkedImportStatus, PartialImport, RecoveryAction,
};

use super::model::offered_actions;
use super::render::{
    error_line, format_select, path_input, progress_line, row, scroll, section_body,
};
use super::text::*;
use super::*;
use crate::lance::view_support::{
    empty_text, field, note, note_text, resizable_pane, section_label, warning_text,
};

impl LanceIoView {
    pub(super) fn render_large_import(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.chunked.operation.is_active();
        let blocked = self.write_block();
        let mut body = section_body()
            .child(note_text("lance.io.chunked_intro"))
            .child(
                row()
                    .child(path_input(
                        "lance.io.chunked_source_label",
                        self.inputs.chunked_source.as_ref(),
                        busy,
                    ))
                    .child(self.browse_button(
                        "lance-io-chunked-browse",
                        PathField::ChunkedSource,
                        busy,
                        cx,
                    ))
                    .child(format_select(
                        "lance.io.chunked_format_label",
                        &self.selects.chunked_format,
                        busy,
                    ))
                    .child(path_input(
                        "lance.io.chunked_table_label",
                        self.inputs.chunked_table.as_ref(),
                        busy,
                    )),
            );
        if let Ok(request) = self.chunked.form.request(self.permission) {
            body = body.child(note(crate::localization::format(
                "lance.io.chunked_destination",
                &[("path", &request.destination().display().to_string())],
            )));
        }
        if let Some(block) = blocked {
            body = body.child(warning_text(write_block_text(block)));
        }
        body = body
            .child(self.run_or_cancel(
                "lance-io-chunked-run",
                "lance.io.chunked_start_button",
                &self.chunked.operation,
                |this| &mut this.chunked.operation,
                Self::start_chunked,
                blocked.map(write_block_text),
                cx,
            ))
            .children(progress_line(
                &self.chunked.operation,
                &self.chunked.progress,
            ));
        if let Some(error) = &self.chunked.error {
            body = body.child(error_line(error));
        }
        if let Some(report) = &self.chunked.report {
            body = body.child(self.chunked_report(report, cx));
        } else if !busy && self.chunked.error.is_none() {
            body = body.child(empty_text("lance.io.chunked_empty"));
        }
        body = body.child(self.render_recovery(cx));
        scroll(body)
    }

    fn chunked_report(&self, report: &ChunkedImportReport, cx: &gpui::App) -> AnyElement {
        let color = match report.status {
            ChunkedImportStatus::Published => Theme::success(),
            ChunkedImportStatus::Cancelled => Theme::text_dim(),
            _ => Theme::warning(),
        };
        let mut body = div().flex().flex_col().gap(px(Theme::scaled(4.0))).child(
            div().text_color(color).child(crate::localization::format(
                "lance.io.chunked_summary",
                &[
                    ("status", &chunked_status_text(report.status)),
                    (
                        "source_rows",
                        &crate::localization::count(report.source_rows),
                    ),
                    (
                        "accepted",
                        &crate::localization::count(report.accepted_rows),
                    ),
                    (
                        "rejected",
                        &crate::localization::count(report.rejected_rows),
                    ),
                    (
                        "checkpoints",
                        &crate::localization::count(report.checkpoints),
                    ),
                ],
            )),
        );
        if let Some(dataset) = &report.dataset {
            body = body.child(note(crate::localization::format(
                "lance.io.chunked_dataset",
                &[("path", &dataset.display().to_string())],
            )));
        }
        if report.resumed_from_rows > 0 {
            body = body.child(note(crate::localization::format(
                "lance.io.chunked_resumed_from",
                &[(
                    "rows",
                    &crate::localization::count(report.resumed_from_rows),
                )],
            )));
        }
        if let Some(version) = report.rolled_back_version {
            body = body.child(note(crate::localization::format(
                "lance.io.chunked_rolled_back",
                &[("version", &version.to_string())],
            )));
        }
        if let Some(failure) = &report.failure {
            body = body.child(warning_text(failure.clone()));
        }
        body = body.children(
            report
                .warnings
                .iter()
                .map(|warning| warning_text(warning.message.clone())),
        );
        if self.chunked.reject_grid.is_some() {
            body = body.child(resizable_pane(
                "lance.io.rejections_label",
                self.chunked.reject_grid.as_ref(),
                "lance.io.rejections_empty",
                160.0,
                cx,
            ));
            if report.rejection_details_truncated {
                body = body.child(note_text("lance.io.rejections_truncated"));
            }
        }
        body.into_any_element()
    }

    fn render_recovery(&self, cx: &mut Context<Self>) -> AnyElement {
        let listing = self.chunked.list_operation.is_active();
        let acting =
            self.chunked.action_operation.is_active() || self.chunked.operation.is_active();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .pt(px(Theme::scaled(8.0)))
            .child(section_label("lance.io.recovery_label"))
            .child(note_text("lance.io.recovery_intro"))
            .child(natural_width(
                Button::new("lance-io-recovery-refresh")
                    .disabled_why(reason(listing, "lance.disabled_reason.busy"))
                    .label(crate::localization::text(
                        "lance.io.recovery_refresh_button",
                    ))
                    .on_click(cx.listener(|this, _, _, cx| this.refresh_partials(cx))),
            ));
        if let Some(root) = &self.chunked.partials_root {
            body = body.child(note(crate::localization::format(
                "lance.io.recovery_folder",
                &[("folder", &root.display().to_string())],
            )));
        }
        if listing {
            body = body.child(note_text("lance.io.recovery_loading"));
        }
        if let Some(error) = &self.chunked.recovery_error {
            body = body.child(error_line(error));
        }
        if let Some(done) = &self.chunked.recovery_done {
            let text = match done {
                RecoveryOutcome::Discarded(run) => {
                    crate::localization::format("lance.io.discarded", &[("run", run)])
                }
                RecoveryOutcome::Published(path) => crate::localization::format(
                    "lance.io.published",
                    &[("path", &path.display().to_string())],
                ),
            };
            body = body.child(div().text_color(Theme::success()).child(text));
        }
        match &self.chunked.partials {
            Some(partials) if partials.is_empty() => {
                body = body.child(empty_text("lance.io.recovery_none"));
            }
            Some(partials) => {
                for partial in partials {
                    body = body.child(self.partial_row(partial, acting, cx));
                }
            }
            None if !listing => {
                body = body.child(empty_text("lance.io.recovery_not_loaded"));
            }
            None => {}
        }
        body.into_any_element()
    }

    fn partial_row(
        &self,
        partial: &PartialImport,
        acting: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let unknown = || crate::localization::text("lance.io.unknown_value");
        let mut details = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(2.0)))
            .child(crate::localization::format(
                "lance.io.partial_summary",
                &[
                    ("run", &partial.run_id),
                    ("table", &partial.table.clone().unwrap_or_else(unknown)),
                    ("state", &run_state_text(partial.state)),
                    (
                        "rows",
                        &crate::localization::count(partial.committed_source_rows),
                    ),
                    (
                        "accepted",
                        &crate::localization::count(partial.accepted_rows),
                    ),
                ],
            ))
            .child(note(crate::localization::format(
                "lance.io.partial_source",
                &[(
                    "path",
                    &partial
                        .source_path
                        .as_ref()
                        .map_or_else(unknown, |path| path.display().to_string()),
                )],
            )));
        if partial.source_changed {
            details = details.child(warning_text(crate::localization::text(
                "lance.io.partial_source_changed",
            )));
        }
        if let Some(failure) = &partial.failure {
            details = details.child(warning_text(failure.clone()));
        }
        let offered = offered_actions(partial, self.permission);
        if offered.is_empty() {
            details = details.child(note_text("lance.io.partial_no_actions"));
        }
        let mut actions = row();
        let shared_partial = (!offered.is_empty()).then(|| Arc::new(partial.clone()));
        for offer in offered {
            let pending_discard = offer.action == RecoveryAction::Discard
                && self.chunked.discard.is_pending(&partial.run_id);
            let label = if pending_discard {
                crate::localization::text("lance.io.discard_confirm_button")
            } else {
                recovery_action_text(offer.action)
            };
            let id = gpui::ElementId::Name(
                format!("lance-io-recovery-{:?}-{}", offer.action, partial.run_id).into(),
            );
            let target = shared_partial
                .clone()
                .expect("offered is non-empty when iterating");
            let action = offer.action;
            // Resume needs the recorded source; every action needs writes.
            let why = self
                .write_block()
                .map(write_block_text)
                .or_else(|| {
                    reason(
                        !offer.enabled && action == RecoveryAction::Resume,
                        "lance.disabled_reason.resume_needs_source",
                    )
                })
                .or_else(|| reason(acting, "lance.disabled_reason.busy"));
            let mut button = Button::new(id)
                .disabled_why(why)
                .label(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.recovery_action(&target, action, cx);
                }));
            button = if action == RecoveryAction::Discard {
                button.danger()
            } else {
                button
            };
            actions = actions.child(button);
            if pending_discard {
                actions = actions.child(
                    Button::new(gpui::ElementId::Name(
                        format!("lance-io-recovery-keep-{}", partial.run_id).into(),
                    ))
                    .label(crate::localization::text("lance.io.discard_keep_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.chunked.discard.clear();
                        cx.notify();
                    })),
                );
            }
        }
        let mut card = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .p(px(Theme::scaled(8.0)))
            .border_1()
            .border_color(Theme::border())
            .rounded(px(Theme::scaled(4.0)))
            .child(details)
            .child(actions);
        if self.chunked.discard.is_pending(&partial.run_id) {
            card = card.child(warning_text(crate::localization::text(
                "lance.io.discard_warning",
            )));
        }
        card.into_any_element()
    }

    pub(super) fn render_code(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let saving = self.code.save_operation.is_active();
        let mut body = section_body()
            .child(note_text("lance.io.code_intro"))
            .child(
                row()
                    .child(format_select(
                        "lance.io.code_source_format_label",
                        &self.selects.code_source,
                        false,
                    ))
                    .child(format_select(
                        "lance.io.code_target_format_label",
                        &self.selects.code_target,
                        false,
                    ))
                    .child(format_select(
                        "lance.io.code_language_label",
                        &self.selects.code_language,
                        false,
                    ))
                    .child(
                        Button::new("lance-io-code-generate")
                            .primary()
                            .label(crate::localization::text("lance.io.code_generate_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.generate_code(cx))),
                    ),
            );
        if let Some(error) = &self.code.error {
            body = body.child(crate::lance::view_support::error_text(error.clone()));
        }
        let Some(generated) = &self.code.generated else {
            return scroll(body.child(empty_text("lance.io.code_empty")));
        };
        body = body
            .children(
                generated
                    .warnings
                    .iter()
                    .map(|warning| warning_text(warning.clone())),
            )
            .child(
                row()
                    .child(
                        Button::new("lance-io-code-copy")
                            .label(crate::localization::text("lance.io.code_copy_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_code(false, cx))),
                    )
                    .child(
                        Button::new("lance-io-code-copy-config")
                            .label(crate::localization::text(
                                "lance.io.code_copy_config_button",
                            ))
                            .on_click(cx.listener(|this, _, _, cx| this.copy_code(true, cx))),
                    )
                    .child(
                        Button::new("lance-io-code-save")
                            .disabled_why(reason(saving, "lance.disabled_reason.busy"))
                            .label(crate::localization::text("lance.io.code_save_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.save_code(cx))),
                    ),
            );
        if self.code.copied {
            body = body.child(note_text("lance.io.code_copied"));
        }
        if let Some(path) = &self.code.saved {
            body = body.child(div().text_color(Theme::success()).child(
                crate::localization::format("lance.io.code_saved", &[("path", path)]),
            ));
        }
        body = body
            .child(field(
                "lance.io.code_label",
                code_block(generated.code.clone()),
            ))
            .child(field(
                "lance.io.code_config_label",
                code_block(generated.config.clone()),
            ));
        scroll(body)
    }
}

fn code_block(code: String) -> AnyElement {
    div()
        .p(px(Theme::scaled(8.0)))
        .rounded(px(Theme::scaled(4.0)))
        .bg(Theme::panel_bg())
        .border_1()
        .border_color(Theme::border())
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size_ratio(0.85)))
        .whitespace_normal()
        .children(
            code.lines()
                .map(|line| div().min_h(px(Theme::scaled(14.0))).child(line.to_owned())),
        )
        .into_any_element()
}
