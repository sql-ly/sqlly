//! The History page: every run on this computer, and undoing one.

use gpui::{AnyElement, Context, IntoElement, ParentElement as _, SharedString, Styled as _, div};
use gpui_component::Disableable as _;
use gpui_component::button::Button;
use sqlly_services::data_change::{EffectKind, HistoryEntry, HistoryEvent};

use super::jobs::HistoryRow;
use super::render::{code, column, gap, line, problem, quiet, strong};
use super::{DataChangeView, HISTORY_PAGE, text};
use crate::theme::Theme;

fn outcome(row: &HistoryRow) -> (String, gpui::Hsla) {
    if row.record.undone_by.is_some() {
        return (
            crate::localization::text("data_change.history.undone"),
            Theme::text_dim(),
        );
    }
    match row.record.last.event {
        HistoryEvent::Committed => (
            crate::localization::text("data_change.history.committed"),
            Theme::success(),
        ),
        HistoryEvent::RolledBack => (
            crate::localization::text("data_change.history.rolled_back"),
            Theme::text_dim(),
        ),
        HistoryEvent::Started | HistoryEvent::Unknown => (
            crate::localization::text("data_change.history.unknown"),
            Theme::error(),
        ),
    }
}

impl DataChangeView {
    pub(super) fn render_history(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = match &self.history {
            None => {
                return quiet(crate::localization::text("data_change.history.loading"))
                    .into_any_element();
            }
            Some(Err(error)) => {
                return problem(text::one_line(&crate::localization::message(error)))
                    .into_any_element();
            }
            Some(Ok(rows)) if rows.is_empty() => {
                return quiet(crate::localization::text("data_change.history.empty"))
                    .into_any_element();
            }
            Some(Ok(rows)) => rows,
        };
        let left = rows.len().saturating_sub(self.history_limit);
        let mut page = column()
            .child(quiet(crate::localization::text(
                "data_change.history.undo_note",
            )))
            .children(
                rows.iter()
                    .take(self.history_limit)
                    .map(|row| self.render_run(row, cx)),
            );
        if left > 0 {
            page = page.child(
                line().child(
                    Button::new("data-change-history-more")
                        .label(crate::localization::format(
                            "data_change.history.show_more",
                            &[("count", &left.to_string())],
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.history_limit += HISTORY_PAGE;
                            cx.notify();
                        })),
                ),
            );
        }
        page.into_any_element()
    }

    fn render_run(&self, row: &HistoryRow, cx: &mut Context<Self>) -> AnyElement {
        let last = &row.record.last;
        let run = last.run;
        let id = |name: &str| SharedString::from(format!("data-change-{name}-{run}"));
        let open = self.expanded == Some(run);
        let (state, color) = outcome(row);
        let idle = self.busy.is_none();
        let committed = last.event == HistoryEvent::Committed && row.record.undone_by.is_none();
        let can_undo = committed && row.has_images && last.kind != EffectKind::Insert;

        let mut buttons = line().child(
            Button::new(id("details"))
                .label(if open {
                    crate::localization::text("data_change.history.hide_details")
                } else {
                    crate::localization::text("data_change.history.details")
                })
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.expanded = (this.expanded != Some(run)).then_some(run);
                    cx.notify();
                })),
        );
        if matches!(last.event, HistoryEvent::Started | HistoryEvent::Unknown) {
            buttons = buttons.child(
                Button::new(id("settle"))
                    .label(crate::localization::text(
                        "data_change.history.check_outcome",
                    ))
                    .disabled(!idle || self.profile.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| this.settle(run, cx))),
            );
        }
        if can_undo {
            buttons = buttons
                .child(
                    Button::new(id("undo"))
                        .label(crate::localization::text("data_change.history.undo"))
                        .disabled(!idle || self.profile.is_none())
                        .on_click(cx.listener(move |this, _, _, cx| this.undo(run, cx))),
                )
                .child(
                    Button::new(id("script"))
                        .label(crate::localization::text("data_change.history.copy_script"))
                        .disabled(!idle)
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.copy_undo_script(run, cx)),
                        ),
                );
        }

        let mut card =
            column()
                .p(gap())
                .border_1()
                .border_color(Theme::border())
                .child(
                    line()
                        .child(strong(state).text_color(color))
                        .child(quiet(text::when(last.at)))
                        .child(text::table(&last.target))
                        .child(quiet(text::row_count(last.kind, last.rows))),
                )
                .children(last.undoes.is_some().then(|| {
                    div().child(crate::localization::text("data_change.history.was_undo"))
                }))
                .child(quiet(self.people_line(last)))
                .child(div().child(text::one_line(&last.reason)))
                .child(buttons);
        if open {
            card = card.child(self.render_run_details(last));
        }
        card.into_any_element()
    }

    /// Who asked, who approved and who ran it. The approver's name was taken
    /// from this computer's list at the time of the run.
    fn people_line(&self, last: &HistoryEntry) -> String {
        let author = text::holder(&last.author_key, self.crew.as_ref());
        match &last.approver {
            Some(approver) => crate::localization::format(
                "data_change.history.people_approved",
                &[("author", &author), ("approver", &text::one_line(approver))],
            ),
            None => crate::localization::format(
                "data_change.history.people_unapproved",
                &[("author", &author)],
            ),
        }
    }

    fn render_run_details(&self, last: &HistoryEntry) -> AnyElement {
        let mut part = column();
        if !last.statement.is_empty() {
            part = part.child(code(text::many_lines(&last.statement)));
        }
        part = part.child(quiet(text::place(&last.target)));
        if let Some(ticket) = &last.ticket {
            part = part.child(quiet(crate::localization::format(
                "data_change.history.ticket",
                &[("ticket", &text::one_line(ticket))],
            )));
        }
        if !last.ran_by.is_empty() {
            part = part.child(quiet(crate::localization::format(
                "data_change.history.ran_by",
                &[("name", &text::one_line(&last.ran_by))],
            )));
        }
        if !last.detail.is_empty() {
            part = part.child(div().child(text::one_line(&last.detail)));
        }
        // They were written before the run, so they speak of it as to come.
        if !last.warnings.is_empty() {
            part = part.child(quiet(crate::localization::text(
                "data_change.history.warnings_then",
            )));
        }
        for warning in &last.warnings {
            part = part.child(div().child(text::warning(warning, last.target.engine)));
        }
        part.child(quiet(crate::localization::format(
            "data_change.history.run_id",
            &[("id", &last.run.to_string())],
        )))
        .into_any_element()
    }
}
