//! Picking a file and settling how it is read.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, ExternalPaths, FontWeight, div, px};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::Input;
use gpui_component::select::Select;
use sqlly_services::staged_import::{FileKind, StageSummary};

use super::{StagedImport, kit};
use crate::localization::{self, format, text};
use crate::theme::Theme;

/// A labelled control.
pub(super) fn field(label: String, control: impl IntoElement) -> Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .w(px(s(200.0)))
        .child(
            div()
                .text_size(px(Theme::font_size_ratio(0.85)))
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(control)
}

pub(super) fn heading(title: String) -> Div {
    div().font_weight(FontWeight::SEMIBOLD).child(title)
}

pub(super) fn section() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(8.0)))
}

/// Controls side by side, aligned at the bottom.
pub(super) fn line() -> Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
}

pub(super) fn dim(text: String) -> Div {
    div().text_color(Theme::text_dim()).child(text)
}

pub(super) fn grid_box(height: f32) -> Div {
    div().w_full().h(px(Theme::scaled(height)))
}

impl StagedImport {
    pub(super) fn drop_zone(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        div()
            .id("staged-import-drop")
            .w_full()
            .p(px(s(24.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_dashed()
            .border_color(Theme::border())
            .flex()
            .flex_col()
            .items_center()
            .gap(px(s(8.0)))
            .drag_over::<ExternalPaths>(|style, _, _, _| style.bg(Theme::row_hover()))
            .on_drop::<ExternalPaths>(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.take_file(paths.paths().first().cloned(), cx);
            }))
            .child(text("workbench.staged_import.ui.drop_here"))
            .child(dim(text("workbench.staged_import.ui.file_kinds")))
            .child(
                Button::new("staged-import-choose")
                    .primary()
                    .label(text("workbench.staged_import.ui.choose_file"))
                    .disabled(self.busy.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.choose_file(cx))),
            )
            .into_any_element()
    }

    pub(super) fn kept_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let list = section().child(heading(text("workbench.staged_import.ui.kept_title")));
        match &self.kept {
            None => list.child(kit::loading()).into_any_element(),
            Some(Err(error)) => list
                .child(
                    div()
                        .text_color(Theme::error())
                        .child(localization::message(&error.0)),
                )
                .into_any_element(),
            Some(Ok(kept)) if kept.is_empty() => list
                .child(dim(text("workbench.staged_import.ui.kept_none")))
                .into_any_element(),
            Some(Ok(kept)) => list
                .child(dim(text("workbench.staged_import.ui.kept_note")))
                .children(
                    kept.iter()
                        .enumerate()
                        .map(|(at, import)| self.kept_row(at, import, cx)),
                )
                .into_any_element(),
        }
    }

    fn kept_row(&self, at: usize, import: &StageSummary, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let created = chrono::DateTime::parse_from_rfc3339(&import.created)
            .map(|at| {
                at.with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            })
            .unwrap_or_default();
        let what = if import.complete {
            format(
                "workbench.staged_import.ui.kept_totals",
                &[
                    ("read", localization::count(import.totals.read)),
                    ("loaded", localization::count(import.totals.loaded)),
                    (
                        "quarantined",
                        localization::count(import.totals.quarantined),
                    ),
                ],
            )
        } else {
            text("workbench.staged_import.ui.kept_broken")
        };
        let asked = self.discarding.as_deref() == Some(import.id.as_str());
        let (open, discard, ask) = (import.id.clone(), import.id.clone(), import.id.clone());
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(10.0)))
            .child(div().child(import.file.clone()))
            .when(!import.target.is_empty(), |row| {
                row.child(dim(import.target.clone()))
            })
            .child(dim(created))
            .child(dim(what))
            .when(import.complete && !asked, |row| {
                row.child(
                    Button::new(("staged-import-open", at))
                        .label(text("workbench.staged_import.ui.open"))
                        .disabled(self.busy.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.open_kept(open.clone(), cx);
                        })),
                )
            })
            .when(!asked, |row| {
                row.child(
                    Button::new(("staged-import-delete", at))
                        .ghost()
                        .label(text("workbench.staged_import.ui.delete"))
                        .disabled(self.busy.is_some())
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.discarding = Some(ask.clone());
                            cx.notify();
                        })),
                )
            })
            .when(asked, |row| {
                row.child(text("workbench.staged_import.ui.delete_question"))
                    .child(
                        Button::new(("staged-import-delete-yes", at))
                            .danger()
                            .label(text("workbench.staged_import.ui.delete"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.discard_kept(&discard, cx);
                            })),
                    )
                    .child(
                        Button::new(("staged-import-delete-no", at))
                            .label(text("workbench.staged_import.ui.keep"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.discarding = None;
                                cx.notify();
                            })),
                    )
            })
    }

    /// How the file will be read, with the evidence and the first rows.
    pub(super) fn format_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.busy.is_some();
        let kind = self.inspection.as_ref().map(|found| found.format.kind);
        let delimited = kind == Some(FileKind::Delimited);
        let table = delimited || kind == Some(FileKind::Excel);
        let controls = &self.controls;
        let mut page = section();
        if !self.templates.is_empty() {
            page = page.child(line().child(field(
                text("workbench.staged_import.ui.use_template"),
                Select::new(&controls.template).disabled(busy).w_full(),
            )));
        }
        let mut choices = line();
        if kind == Some(FileKind::Excel) {
            choices = choices.child(field(
                text("workbench.staged_import.ui.sheet"),
                Select::new(&controls.sheet).disabled(busy).w_full(),
            ));
        }
        // After a failed look the kind is not known; these can repair it.
        if delimited || kind == Some(FileKind::JsonLines) || kind.is_none() {
            choices = choices.child(field(
                text("workbench.staged_import.ui.encoding"),
                Select::new(&controls.encoding).disabled(busy).w_full(),
            ));
        }
        if delimited {
            choices = choices.child(field(
                text("workbench.staged_import.ui.delimiter"),
                Select::new(&controls.delimiter).disabled(busy).w_full(),
            ));
        }
        if table {
            choices = choices
                .child(field(
                    text("workbench.staged_import.ui.header"),
                    Select::new(&controls.header).disabled(busy).w_full(),
                ))
                .child(field(
                    text("workbench.staged_import.ui.skip_lines"),
                    Input::new(&controls.skip).w_full(),
                ))
                .child(
                    Button::new("staged-import-skip")
                        .label(text("workbench.staged_import.ui.apply"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            let typed = this.controls.skip.read(cx).value();
                            this.overrides.skip_rows = typed.trim().parse().ok();
                            this.inspect(cx);
                        })),
                );
        }
        page = page.child(choices);
        if let Some(found) = &self.inspection {
            page = page
                .children(
                    found
                        .evidence
                        .iter()
                        .map(|why| dim(localization::message(why))),
                )
                .when(found.unsure, |page| {
                    page.child(
                        div()
                            .text_color(Theme::warning())
                            .child(text("workbench.staged_import.ui.unsure")),
                    )
                })
                .children(
                    self.preview_grid
                        .clone()
                        .map(|grid| grid_box(280.0).child(grid)),
                );
        }
        page.child(
            line()
                .child(
                    Button::new("staged-import-read")
                        .primary()
                        .label(text("workbench.staged_import.ui.check_file"))
                        .disabled(busy || self.inspection.is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.stage_it(cx))),
                )
                .child(self.back_button(cx)),
        )
        .into_any_element()
    }

    pub(super) fn back_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("staged-import-back")
            .label(text("workbench.staged_import.ui.other_file"))
            .disabled(self.busy.is_some())
            .on_click(cx.listener(|this, _, _, cx| {
                this.leave_stage(cx);
                cx.notify();
            }))
    }
}
