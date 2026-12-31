//! The window's frame, the connection line and the Change page.

use gpui::{
    AnyElement, Context, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, Textarea};
use gpui_component::select::Select;
use gpui_component::tab::{Tab, TabBar};
use sqlly_core::DatabaseType;
use sqlly_services::data_change::{Change, Effect, RunOutcome, Warning, undo_limits};

use super::{AiReview, DataChangeView, PAGES, Page, Task, text};
use crate::dialog::Dialog;
use crate::notebook::connection::environment_badge;
use crate::theme::Theme;

pub(super) fn gap() -> gpui::Pixels {
    px(Theme::scaled(10.0))
}

pub(super) fn column() -> gpui::Div {
    div().flex().flex_col().gap(gap())
}

pub(super) fn line() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap(gap())
}

/// Grey text under or beside a control.
pub(super) fn quiet(value: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(px(Theme::font_size_ratio(0.88)))
        .text_color(Theme::text_dim())
        .child(value.into())
}

pub(super) fn strong(value: impl Into<SharedString>) -> gpui::Div {
    div()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(value.into())
}

pub(super) fn problem(value: impl Into<SharedString>) -> gpui::Div {
    div().text_color(Theme::error()).child(value.into())
}

/// A label with its control below it.
pub(super) fn field(label: impl Into<SharedString>, control: impl IntoElement) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(4.0)))
        .child(quiet(label))
        .child(control)
}

/// SQL that cannot be edited here.
pub(super) fn code(value: String) -> gpui::Div {
    div()
        .p(gap())
        .border_1()
        .border_color(Theme::border())
        .bg(Theme::panel_bg())
        .font_family(Theme::editor_font_family())
        .child(SharedString::from(value))
}

impl DataChangeView {
    /// Whether the statement and the connection must stay as they are.
    fn locked(&self) -> bool {
        self.busy
            .as_ref()
            .is_some_and(|b| !matches!(b.task, Task::Preview | Task::Undo(_)))
    }

    fn render_connection(&self) -> AnyElement {
        let mut row = line().child(
            div().w(px(Theme::scaled(260.0))).child(
                Select::new(&self.connection_select)
                    .w_full()
                    .placeholder(crate::localization::text(
                        "data_change.connection.placeholder",
                    ))
                    .accessibility_label(crate::localization::text("data_change.connection.label"))
                    .disabled(self.locked()),
            ),
        );
        let Some(profile) = self.current_profile() else {
            if self.profile.is_some() {
                row = row.child(problem(crate::localization::text(
                    "data_change.errors.connection_gone",
                )));
            }
            return row.into_any_element();
        };
        row = row
            .child(environment_badge(profile.environment))
            .child(quiet(text::one_line(&match profile
                .database
                .as_deref()
                .filter(|d| *d != profile.server)
            {
                Some(database) => format!("{} · {database}", profile.server),
                None => profile.server.clone(),
            })));
        if !self.is_production() {
            return row.into_any_element();
        }
        column()
            .child(row)
            .child(
                div()
                    .px(gap())
                    .py(px(Theme::scaled(6.0)))
                    .bg(Theme::error())
                    .text_color(Theme::ink_on(Theme::error()))
                    .child(crate::localization::text(
                        "data_change.connection.production",
                    )),
            )
            .into_any_element()
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let selected = PAGES.iter().position(|p| *p == self.page).unwrap_or(0);
        let this = cx.entity();
        TabBar::new("data-change-tabs")
            .underline()
            .selected_index(selected)
            .on_click(move |index: &usize, _window, app| {
                if let Some(page) = PAGES.get(*index) {
                    this.update(app, |view, cx| view.show_page(*page, cx));
                }
            })
            .children(PAGES.map(|page| {
                Tab::new().label(match page {
                    Page::Change => crate::localization::text("data_change.window.change_tab"),
                    Page::History => crate::localization::text("data_change.window.history_tab"),
                    Page::People => crate::localization::text("data_change.window.people_tab"),
                })
            }))
    }

    fn render_notice(&self) -> Option<AnyElement> {
        let notice = self.notice.as_ref()?;
        let message = text::one_line(&crate::localization::message(&notice.message));
        let color = if notice.error {
            Theme::error()
        } else {
            Theme::info()
        };
        Some(
            div()
                .px(gap())
                .py(px(Theme::scaled(6.0)))
                .border_1()
                .border_color(color)
                .text_color(if notice.error { color } else { Theme::text() })
                .child(message)
                .into_any_element(),
        )
    }

    fn render_busy(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let busy = self.busy.as_ref()?;
        if self.review.is_some() || busy.task == Task::Local {
            return None;
        }
        let what = if busy.stopping {
            crate::localization::text("data_change.busy.stopping")
        } else if !busy.started {
            crate::localization::text("data_change.busy.connecting")
        } else {
            match busy.task {
                Task::Preview | Task::Undo(_) => {
                    crate::localization::text("data_change.busy.previewing")
                }
                Task::Run => crate::localization::text("data_change.busy.running"),
                Task::Settle(_) => crate::localization::text("data_change.busy.checking"),
                Task::Local => return None,
            }
        };
        Some(
            line()
                .child(what)
                .child(
                    Button::new("data-change-cancel")
                        .label(crate::localization::text("data_change.busy.cancel"))
                        .disabled(busy.stopping)
                        .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                )
                .into_any_element(),
        )
    }

    /// The last look before a run, with everything the connection asks for.
    fn render_review(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let review = self.review.as_ref()?;
        let title = if review.ask.production {
            crate::localization::text("data_change.review.production_title")
        } else {
            crate::localization::text("data_change.review.title")
        };
        let accent = if review.ask.production {
            Theme::error()
        } else {
            Theme::warning()
        };
        let ai = match &review.ai {
            AiReview::NotNeeded => None,
            AiReview::Reading => Some(quiet(crate::localization::text(
                "data_change.review.ai_reading",
            ))),
            AiReview::Ready(answer) => Some(field(
                crate::localization::text("data_change.review.ai_answer"),
                div().child(text::many_lines(answer)),
            )),
        };
        Some(
            column()
                .p(gap())
                .border_1()
                .border_color(accent)
                .child(strong(title).text_color(accent))
                .child(text::many_lines(&review.ask.bottom_line))
                .children(review.ask.production.then(|| {
                    text::many_lines(&crate::localization::format(
                        "shell.mutation_review.runs_on",
                        &[("place", &review.ask.place)],
                    ))
                }))
                .when(review.ask.unbounded, |el| {
                    el.child(problem(crate::localization::text(
                        "data_change.review.unbounded",
                    )))
                })
                .children(ai)
                .child(
                    line()
                        .child(
                            Button::new("data-change-review-cancel")
                                .label(crate::localization::text("data_change.review.cancel"))
                                .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
                        )
                        .child(
                            Button::new("data-change-review-run")
                                .label(crate::localization::text("data_change.review.run"))
                                .danger()
                                .disabled(review.ai == AiReview::Reading)
                                .on_click(cx.listener(|this, _, _, cx| this.confirm(cx))),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_finished(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let finished = self.finished.as_ref()?;
        let run = finished.run;
        let mut card = column().p(gap()).border_1();
        card = match &finished.outcome {
            RunOutcome::Committed => card.border_color(Theme::success()).child(
                strong(crate::localization::format(
                    "data_change.outcome.committed",
                    &[("count", &finished.rows.to_string())],
                ))
                .text_color(Theme::success()),
            ),
            RunOutcome::RolledBack(error) => card
                .border_color(Theme::warning())
                .child(strong(crate::localization::text(
                    "data_change.outcome.rolled_back",
                )))
                .child(text::one_line(&crate::localization::message(&error.0))),
            RunOutcome::Unknown => card
                .border_color(Theme::error())
                .child(
                    strong(crate::localization::text("data_change.outcome.unknown"))
                        .text_color(Theme::error()),
                )
                .child(crate::localization::text(
                    "data_change.outcome.unknown_detail",
                ))
                .child(
                    line().child(
                        Button::new("data-change-settle")
                            .label(crate::localization::text(
                                "data_change.outcome.check_outcome",
                            ))
                            .disabled(self.busy.is_some())
                            .on_click(cx.listener(move |this, _, _, cx| this.settle(run, cx))),
                    ),
                ),
        };
        if finished.trigger && matches!(finished.outcome, RunOutcome::RolledBack(_)) {
            card = card.child(crate::localization::text(
                "data_change.outcome.trigger_wrote",
            ));
        }
        if let Some(error) = &finished.problem {
            card = card.child(text::one_line(&crate::localization::message(error)));
        }
        if !finished.also_changed.is_empty() {
            card = card.child(crate::localization::format(
                "data_change.outcome.also_changed",
                &[(
                    "columns",
                    &text::one_line(&finished.also_changed.join(", ")),
                )],
            ));
        }
        if let Some(error) = &finished.receipt_error {
            card = card.child(problem(crate::localization::format(
                "data_change.outcome.receipt_not_saved",
                &[(
                    "error",
                    &text::one_line(&crate::localization::message(error)),
                )],
            )));
        }
        Some(card.into_any_element())
    }

    pub(super) fn render_effect(
        &self,
        effect: &Effect,
        engine: DatabaseType,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let mut warnings: Vec<String> = effect
            .warnings
            .iter()
            .map(|w| text::warning(w, engine))
            .collect();
        if undo_limits(&effect.warnings) {
            warnings.push(crate::localization::text("data_change.warning.undo_limits"));
        }
        if !effect.hidden.is_empty() {
            warnings.push(crate::localization::format(
                "data_change.warning.hidden",
                &[("columns", &text::one_line(&effect.hidden.join(", ")))],
            ));
        }
        let serious = effect.warnings.iter().any(|w| {
            matches!(
                w,
                Warning::Trigger { .. }
                    | Warning::HiddenTriggers
                    | Warning::HiddenForeignKeys
                    | Warning::RowPolicy
                    | Warning::HiddenRowPolicies
                    | Warning::KeyChecksWereOff
                    | Warning::ReplicaRole
                    | Warning::ServerChanged
                    | Warning::Cascade { .. }
            )
        });
        let color = if serious {
            Theme::warning()
        } else {
            Theme::text()
        };
        column()
            .child(
                line()
                    .child(strong(text::row_count(effect.kind, effect.row_count)))
                    .child(
                        Checkbox::new("data-change-all-columns")
                            .label(crate::localization::text("data_change.rows.all_columns"))
                            .checked(self.show_all)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.show_all = *checked;
                                this.rebuild_grid(cx);
                            })),
                    )
                    .children(self.rows_left_out().map(|(shown, total)| {
                        quiet(crate::localization::format(
                            "data_change.rows.partial",
                            &[("shown", &shown.to_string()), ("total", &total.to_string())],
                        ))
                    })),
            )
            .children(
                warnings
                    .into_iter()
                    .map(|w| div().text_color(color).child(w)),
            )
            .children(self.grid.clone().map(|grid| {
                div()
                    .h(px(Theme::scaled(240.0)))
                    .flex_none()
                    .border_1()
                    .border_color(Theme::border())
                    .child(grid)
            }))
            .into_any_element()
    }

    fn render_draft(&self, cx: &mut Context<Self>) -> AnyElement {
        let locked = self.locked();
        let undoing = self
            .draft
            .as_ref()
            .filter(|d| matches!(d.preview.change, Change::Restore { .. }));
        let mut page = column();
        page = if let Some(draft) = undoing {
            page.child(strong(crate::localization::format(
                "data_change.change.undo_title",
                &[("table", &text::table(&draft.preview.target))],
            )))
            .child(quiet(crate::localization::text(
                "data_change.change.undo_detail",
            )))
            .child(
                line().child(
                    Button::new("data-change-discard-undo")
                        .label(crate::localization::text("data_change.change.discard_undo"))
                        .disabled(locked)
                        .on_click(cx.listener(|this, _, _, cx| this.close_request(cx))),
                ),
            )
        } else {
            page.child(field(
                crate::localization::text("data_change.change.statement_label"),
                Textarea::new(&self.sql).disabled(locked),
            ))
            .child(quiet(crate::localization::text(
                "data_change.change.statement_rules",
            )))
        };
        let Some(draft) = &self.draft else {
            return page.into_any_element();
        };

        let forced = self.approval_forced();
        let has_reason = !self.reason.read(cx).value().trim().is_empty();
        page.child(self.render_effect(&draft.preview.effect, draft.preview.target.engine, cx))
            .child(field(
                crate::localization::text("data_change.change.reason_label"),
                Input::new(&self.reason).disabled(locked),
            ))
            .child(field(
                crate::localization::text("data_change.change.ticket_label"),
                Input::new(&self.work_item).disabled(locked),
            ))
            .child(
                Checkbox::new("data-change-second-person")
                    .label(crate::localization::text(
                        "data_change.change.second_person",
                    ))
                    .checked(self.needs_second_person())
                    .disabled(forced || locked)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                        this.second_person = Some(*checked);
                        cx.notify();
                    })),
            )
            .when(forced, |el| {
                el.child(quiet(crate::localization::text(
                    "data_change.change.second_person_forced",
                )))
            })
            .when(!has_reason, |el| {
                el.child(quiet(crate::localization::text(
                    "data_change.change.reason_needed",
                )))
            })
            .into_any_element()
    }

    fn render_page(&self, cx: &mut Context<Self>) -> AnyElement {
        match self.page {
            Page::Change => column()
                .children(self.render_review(cx))
                .children(self.render_finished(cx))
                .child(match &self.opened {
                    Some(opened) => self.render_request(opened, cx),
                    None => self.render_draft(cx),
                })
                .into_any_element(),
            Page::History => self.render_history(cx),
            Page::People => self.render_people(cx),
        }
    }

    fn footer(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let idle = self.busy.is_none();
        let refusal = self.run_refusal();
        let mut buttons = Vec::new();
        if let Some(reason) = &refusal {
            buttons.push(
                quiet(reason.clone())
                    .max_w(px(Theme::scaled(420.0)))
                    .into_any_element(),
            );
        }
        if self.opened.is_some() {
            buttons.push(
                Button::new("data-change-run")
                    .label(crate::localization::text("data_change.request.run"))
                    .primary()
                    .disabled(!idle || refusal.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.run(cx)))
                    .into_any_element(),
            );
            return buttons;
        }
        let ready = self.draft.is_some() && !self.reason.read(cx).value().trim().is_empty();
        buttons.push(
            Button::new("data-change-preview")
                .label(crate::localization::text("data_change.change.preview"))
                .when(self.draft.is_none(), |b| b.primary())
                .disabled(!idle || self.profile.is_none())
                .on_click(cx.listener(|this, _, _, cx| this.preview(cx)))
                .into_any_element(),
        );
        if self.draft.is_some() {
            buttons.push(
                Button::new("data-change-save")
                    .label(crate::localization::text("data_change.change.save_request"))
                    .primary()
                    .disabled(!idle || !ready)
                    .on_click(cx.listener(|this, _, _, cx| this.save_request(cx)))
                    .into_any_element(),
            );
            buttons.push(
                Button::new("data-change-run-now")
                    .label(crate::localization::text("data_change.change.run_now"))
                    .disabled(!idle || !ready || refusal.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.create_request(None, cx)))
                    .into_any_element(),
            );
        }
        buttons
    }
}

impl Render for DataChangeView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.clear_reason) {
            for input in [&self.reason, &self.work_item] {
                input.update(cx, |state, cx| state.set_value("", window, cx));
            }
        }
        let unsaved = self.draft.is_some() && self.opened.is_none();
        self.frame.set_dirty(unsaved || self.is_running());
        let focus = self.focus_handle.clone();
        let mut dialog = Dialog::new("data-change", |this: &mut Self| &mut this.frame)
            .title(crate::localization::text("data_change.window.title"))
            .key_context("DataChange")
            .track_focus(&focus)
            .bare_body()
            .dismiss_on_scrim_click(false)
            .on_close(|this, _window, cx| this.close(cx))
            .child(
                column()
                    .flex_none()
                    .p(gap())
                    .child(self.render_connection())
                    .child(self.render_tabs(cx))
                    .children(self.render_busy(cx))
                    .children(self.render_notice()),
            )
            .child(
                div()
                    .id(("data-change-body", self.scroll_key))
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .p(gap())
                    .child(self.render_page(cx)),
            );
        if self.page == Page::Change {
            dialog = dialog.leading_button(
                Button::new("data-change-open")
                    .label(crate::localization::text("data_change.window.open_request"))
                    .disabled(self.busy.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.choose_request(cx))),
            );
            for button in self.footer(cx) {
                dialog = dialog.button(button);
            }
        }
        dialog.build(self, window, cx)
    }
}
