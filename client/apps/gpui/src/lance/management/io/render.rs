//! Convert and media folder sections, plus render helpers shared with
//! `render_import`.

use crate::lance::view_support::{DisabledWhy as _, reason};
use gpui::{AnyElement, Context, Div, Entity, ParentElement, Styled, div, px};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use gpui_component::radio::Radio;
use gpui_component::scroll::ScrollableElement as _;
use gpui_component::select::{Select, SelectState};
use sqlly_lance::transfer::{ConversionReport, MediaStorage};

use super::model::{WriteBlock, phase_key};
use super::text::*;
use super::*;
use crate::lance::management::management_error_message;
use crate::lance::view_model::OperationPhase;
use crate::lance::view_support::{
    empty_text, error_text, field, note, note_text, resizable_pane, warning_text,
};

pub(super) fn section_body() -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(8.0)))
        .px(px(Theme::scaled(12.0)))
        .py(px(Theme::scaled(8.0)))
}

pub(super) fn scroll(body: Div) -> AnyElement {
    div()
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .overflow_y_scrollbar()
        .child(body)
        .into_any_element()
}

pub(super) fn row() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
}

pub(super) fn path_input(
    label_key: &'static str,
    input: Option<&Entity<InputState>>,
    disabled: bool,
) -> AnyElement {
    field(
        label_key,
        input.map_or_else(
            || div().into_any_element(),
            |input| {
                Input::new(input)
                    .w(px(Theme::scaled(360.0)))
                    .disabled(disabled)
                    .into_any_element()
            },
        ),
    )
}

pub(super) fn format_select(
    label_key: &'static str,
    select: &Entity<SelectState<Vec<String>>>,
    disabled: bool,
) -> AnyElement {
    field(
        label_key,
        Select::new(select)
            .w(px(Theme::scaled(140.0)))
            .disabled(disabled)
            .into_any_element(),
    )
}

/// The running line for an operation: its last reported phase and counts,
/// or a plain working/cancelling note before the first report.
pub(super) fn progress_line(
    operation: &OperationState,
    progress: &ProgressCell,
) -> Option<AnyElement> {
    if !operation.is_active() {
        return None;
    }
    if operation.phase() == OperationPhase::CancelRequested {
        return Some(note_text("lance.io.cancelling"));
    }
    let latest = progress.lock().ok().and_then(|slot| *slot);
    Some(match latest {
        Some(progress) => note(crate::localization::format(
            "lance.io.progress",
            &[
                (
                    "phase",
                    &crate::localization::text(phase_key(progress.phase)),
                ),
                ("rows", &crate::localization::count(progress.rows)),
                ("batches", &crate::localization::count(progress.batches)),
                ("bytes", &crate::localization::count(progress.bytes)),
            ],
        )),
        None => note_text("lance.io.working"),
    })
}

pub(super) fn error_line(error: &ManagementError) -> AnyElement {
    error_text(management_error_message(error))
}

impl LanceIoView {
    pub(super) fn write_block(&self) -> Option<WriteBlock> {
        WriteBlock::from_permission(self.permission)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn run_or_cancel(
        &self,
        id: &'static str,
        label_key: &'static str,
        operation: &OperationState,
        cancel: fn(&mut Self) -> &mut OperationState,
        run: fn(&mut Self, &mut Context<Self>),
        blocked: Option<String>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        // Natural width: in a column body a bare button stretches to the
        // full panel width.
        let button = if operation.is_active() {
            Button::new(id)
                .disabled_why(reason(
                    operation.phase() == OperationPhase::CancelRequested,
                    "lance.disabled_reason.cancelling",
                ))
                .label(crate::localization::text("lance.io.cancel_button"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cancel(this).cancel();
                    cx.notify();
                }))
                .into_any_element()
        } else {
            Button::new(id)
                .primary()
                .disabled_why(blocked)
                .label(crate::localization::text(label_key))
                .on_click(cx.listener(move |this, _, _, cx| run(this, cx)))
                .into_any_element()
        };
        div().flex().flex_row().child(button).into_any_element()
    }

    pub(super) fn browse_button(
        &self,
        id: &'static str,
        field: PathField,
        disabled: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        Button::new(id)
            .disabled_why(reason(disabled, "lance.disabled_reason.busy"))
            .label(crate::localization::text("lance.io.browse_button"))
            .on_click(cx.listener(move |this, _, _, cx| this.choose_path(field, cx)))
            .into_any_element()
    }

    pub(super) fn render_convert(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.convert.operation.is_active();
        let mut body = section_body()
            .child(note_text("lance.io.convert_intro"))
            .child(
                row()
                    .child(path_input(
                        "lance.io.convert_source_label",
                        self.inputs.convert_source.as_ref(),
                        busy,
                    ))
                    .child(self.browse_button(
                        "lance-io-convert-source-browse",
                        PathField::ConvertSource,
                        busy,
                        cx,
                    ))
                    .child(format_select(
                        "lance.io.convert_source_format_label",
                        &self.selects.convert_source_format,
                        busy,
                    )),
            )
            .child(
                row()
                    .child(path_input(
                        "lance.io.convert_target_label",
                        self.inputs.convert_target.as_ref(),
                        busy,
                    ))
                    .child(self.browse_button(
                        "lance-io-convert-target-browse",
                        PathField::ConvertTarget,
                        busy,
                        cx,
                    ))
                    .child(format_select(
                        "lance.io.convert_target_format_label",
                        &self.selects.convert_target_format,
                        busy,
                    )),
            )
            .child(note_text("lance.io.convert_never_overwrites"))
            .child(self.run_or_cancel(
                "lance-io-convert-run",
                "lance.io.convert_button",
                &self.convert.operation,
                |this| &mut this.convert.operation,
                Self::run_convert,
                None,
                cx,
            ));
        body = body.children(progress_line(
            &self.convert.operation,
            &self.convert.progress,
        ));
        if let Some(error) = &self.convert.error {
            body = body.child(error_line(error));
        }
        if let Some(report) = &self.convert.report {
            body = body.child(conversion_report(
                report,
                self.convert.loss_grid.as_ref(),
                cx,
            ));
        } else if !busy && self.convert.error.is_none() {
            body = body.child(empty_text("lance.io.convert_empty"));
        }
        scroll(body)
    }

    pub(super) fn render_media(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let scanning = self.media.scan_operation.is_active();
        let importing = self.media.import_operation.is_active();
        let busy = scanning || importing;
        let this = cx.entity();
        let storage_radio =
            |id: &'static str, storage: MediaStorage, checked: Option<MediaStorage>| {
                let this = this.clone();
                Radio::new(id)
                    .checked(checked == Some(storage))
                    .disabled(busy)
                    .label(storage_text(storage))
                    .on_click(move |_: &bool, _, app| {
                        this.update(app, |this, cx| {
                            if this.media.form.storage != Some(storage) {
                                this.media.form.storage = Some(storage);
                                this.media.receipt = None;
                                this.validation = None;
                                cx.notify();
                            }
                        });
                    })
            };
        let chosen = self.media.form.storage;
        let mut body = section_body()
            .child(note_text("lance.io.media_intro"))
            .child(
                row()
                    .child(path_input(
                        "lance.io.media_folder_label",
                        self.inputs.media_folder.as_ref(),
                        busy,
                    ))
                    .child(self.browse_button(
                        "lance-io-media-browse",
                        PathField::MediaFolder,
                        busy,
                        cx,
                    )),
            )
            .child(field(
                "lance.io.storage_label",
                div()
                    .flex()
                    .flex_col()
                    .gap(px(Theme::scaled(4.0)))
                    .child(storage_radio(
                        "lance-io-storage-embedded",
                        MediaStorage::EmbeddedBytes,
                        chosen,
                    ))
                    .child(storage_radio(
                        "lance-io-storage-uri",
                        MediaStorage::UriReference,
                        chosen,
                    ))
                    .into_any_element(),
            ));
        if chosen.is_none() {
            body = body.child(warning_text(crate::localization::text(
                "lance.io.storage_choice_required_note",
            )));
        }
        body = body
            .child(
                Checkbox::new("lance-io-media-unrecognized")
                    .label(crate::localization::text(
                        "lance.io.include_unrecognized_checkbox",
                    ))
                    .checked(self.media.form.include_unrecognized)
                    .disabled(busy)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.media.form.include_unrecognized = *checked;
                        this.clear_media_scan();
                        cx.notify();
                    })),
            )
            .child(note_text("lance.io.media_symlink_note"))
            .child(self.run_or_cancel(
                "lance-io-media-scan",
                "lance.io.scan_button",
                &self.media.scan_operation,
                |this| &mut this.media.scan_operation,
                Self::scan_media,
                reason(importing, "lance.disabled_reason.busy"),
                cx,
            ))
            .children(progress_line(
                &self.media.scan_operation,
                &self.media.progress,
            ));
        if let Some(error) = &self.media.error {
            body = body.child(error_line(error));
        }
        match &self.media.manifest {
            Some(manifest) => {
                body = body
                    .child(note(crate::localization::format(
                        "lance.io.manifest_summary",
                        &[
                            ("status", &scan_status_text(manifest.status)),
                            ("files", &crate::localization::count(manifest.entries.len())),
                            ("bytes", &crate::localization::count(manifest.total_bytes)),
                            (
                                "quarantined",
                                &crate::localization::count(manifest.quarantined),
                            ),
                        ],
                    )))
                    // The scan summary above and the Set aside grid already
                    // report quarantined files, in the UI language.
                    .children(
                        manifest
                            .warnings
                            .iter()
                            .filter(|warning| warning.code != "media_quarantined")
                            .map(|warning| warning_text(warning.message.clone())),
                    )
                    .child(resizable_pane(
                        "lance.io.manifest_label",
                        self.media.entry_grid.as_ref(),
                        "lance.io.manifest_empty",
                        200.0,
                        cx,
                    ))
                    .child(resizable_pane(
                        "lance.io.quarantine_label",
                        self.media.quarantine_grid.as_ref(),
                        "lance.io.quarantine_empty",
                        if manifest.quarantine.is_empty() {
                            0.0
                        } else {
                            160.0
                        },
                        cx,
                    ));
                if manifest.quarantine_truncated {
                    body = body.child(note_text("lance.io.quarantine_truncated"));
                }
                body = body.child(self.render_media_import(cx));
            }
            None if !busy && self.media.error.is_none() => {
                body = body.child(empty_text("lance.io.media_empty"));
            }
            None => {}
        }
        scroll(body)
    }

    fn render_media_import(&self, cx: &mut Context<Self>) -> AnyElement {
        let importing = self.media.import_operation.is_active();
        let blocked = self.write_block();
        let destination = self.connection_root.as_ref().map_or_else(
            || crate::localization::text("lance.io.media_no_local_root"),
            |root| {
                crate::localization::format(
                    "lance.io.media_destination",
                    &[("folder", &root.display().to_string())],
                )
            },
        );
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .child(note(destination))
            .child(
                row()
                    .child(path_input(
                        "lance.io.media_table_label",
                        self.inputs.media_table.as_ref(),
                        importing,
                    ))
                    .child(self.run_or_cancel(
                        "lance-io-media-import",
                        "lance.io.media_import_button",
                        &self.media.import_operation,
                        |this| &mut this.media.import_operation,
                        Self::import_media,
                        blocked.map(write_block_text).or_else(|| {
                            reason(
                                self.connection_root.is_none(),
                                "lance.disabled_reason.needs_local_root",
                            )
                        }),
                        cx,
                    )),
            );
        if let Some(block) = blocked {
            body = body.child(warning_text(write_block_text(block)));
        }
        body = body.children(progress_line(
            &self.media.import_operation,
            &self.media.progress,
        ));
        if let Some(receipt) = &self.media.receipt {
            body = body.child(div().text_color(Theme::success()).child(
                crate::localization::format(
                    "lance.io.media_imported",
                    &[
                        ("rows", &crate::localization::count(receipt.rows)),
                        ("table", &receipt.table),
                        ("storage", &storage_text(receipt.storage)),
                        ("path", &receipt.dataset.display().to_string()),
                    ],
                ),
            ));
        }
        body.into_any_element()
    }
}

/// Status, validation result and measured losses of a conversion.
pub(super) fn conversion_report(
    report: &ConversionReport,
    loss_grid: Option<&Entity<SqllyDataTable>>,
    cx: &gpui::App,
) -> AnyElement {
    let status = conversion_status_text(report.status);
    let color = match report.status {
        sqlly_lance::transfer::ConversionStatus::Validated => Theme::success(),
        sqlly_lance::transfer::ConversionStatus::Cancelled => Theme::text_dim(),
        _ => Theme::warning(),
    };
    let mut body =
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(4.0)))
            .child(div().text_color(color).child(crate::localization::format(
                "lance.io.conversion_summary",
                &[
                    ("status", &status),
                    ("rows", &crate::localization::count(report.rows)),
                    (
                        "output",
                        &report.output.as_ref().map_or_else(
                            || crate::localization::text("lance.io.no_output"),
                            |path| path.display().to_string(),
                        ),
                    ),
                ],
            )));
    if let Some(version) = report.source_version {
        body = body.child(note(crate::localization::format(
            "lance.io.source_version",
            &[("version", &version.to_string())],
        )));
    }
    body = body.child(match &report.validation {
        Some(validation) => {
            let yes_no = |value: bool| {
                crate::localization::text(if value {
                    "lance.io.check_passed"
                } else {
                    "lance.io.check_failed"
                })
            };
            let checksum = match validation.checksum_matches {
                Some(matches) => yes_no(matches),
                None => crate::localization::text("lance.io.check_not_compared"),
            };
            note(crate::localization::format(
                "lance.io.validation_summary",
                &[
                    (
                        "source_rows",
                        &crate::localization::count(validation.source_rows),
                    ),
                    (
                        "output_rows",
                        &crate::localization::count(validation.output_rows),
                    ),
                    ("rows", &yes_no(validation.row_count_matches)),
                    ("types", &yes_no(validation.types_match)),
                    ("checksum", &checksum),
                ],
            ))
        }
        None => note_text("lance.io.validation_not_run"),
    });
    body = body.children(
        report
            .warnings
            .iter()
            .map(|warning| warning_text(warning.message.clone())),
    );
    if report.losses.is_empty() {
        if report.validation.is_some() {
            body = body.child(note_text("lance.io.no_losses"));
        }
    } else {
        body = body.child(resizable_pane(
            "lance.io.losses_label",
            loss_grid,
            "lance.io.losses_see_list",
            160.0,
            cx,
        ));
        if loss_grid.is_none() {
            body = body.children(
                report
                    .losses
                    .iter()
                    .map(|loss| note(format!("{}: {}", loss_kind_text(loss.kind), loss.detail))),
            );
        }
    }
    body.into_any_element()
}
