//! A request somebody saved, read-only, with the decision controls.

use gpui::{AnyElement, Context, IntoElement, ParentElement as _, div};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::Input;
use sqlly_services::data_change::{Change, ChangeRequest};

use super::render::{code, column, field, line, problem, quiet, strong};
use super::{DataChangeView, Opened, text};

/// A label and a value on one line.
fn fact(label: String, value: String) -> impl IntoElement {
    line().child(quiet(label)).child(div().child(value))
}

impl DataChangeView {
    pub(super) fn render_request(&self, opened: &Opened, cx: &mut Context<Self>) -> AnyElement {
        let body = &opened.request.body;
        let crew = self.crew.as_ref();
        let mut page = column().child(
            line()
                .child(strong(match &body.change {
                    Change::Statement { .. } => crate::localization::format(
                        "data_change.request.change_title",
                        &[("table", &text::table(&body.target))],
                    ),
                    Change::Restore { .. } => crate::localization::format(
                        "data_change.request.undo_title",
                        &[("table", &text::table(&body.target))],
                    ),
                }))
                .child(
                    Button::new("data-change-close-request")
                        .label(crate::localization::text("data_change.request.back"))
                        .disabled(self.busy.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.close_request(cx))),
                ),
        );
        if let Change::Statement { sql } = &body.change {
            page = page.child(code(text::many_lines(sql)));
        }
        page = page
            .child(fact(
                crate::localization::text("data_change.request.target"),
                text::place(&body.target),
            ))
            .child(fact(
                crate::localization::text("data_change.request.reason"),
                text::many_lines(&body.reason),
            ));
        if let Some(ticket) = &body.ticket {
            page = page.child(fact(
                crate::localization::text("data_change.request.ticket"),
                text::one_line(ticket),
            ));
        }
        page = page
            .child(fact(
                crate::localization::text("data_change.request.author"),
                text::holder(&opened.request.signed.key, crew),
            ))
            .child(fact(
                crate::localization::text("data_change.request.created"),
                text::when(body.created),
            ))
            .child(fact(
                crate::localization::text("data_change.request.expires"),
                text::when(body.expires),
            ));
        if let Some(path) = &opened.path {
            page = page.child(fact(
                crate::localization::text("data_change.request.file"),
                text::one_line(&path.display().to_string()),
            ));
        }
        let shown = self.shown_body();
        let effect = shown.as_ref().map_or(&body.effect, |shown| &shown.effect);
        page.child(self.render_effect(effect, body.target.engine, cx))
            .child(self.render_approval(opened, cx))
            .into_any_element()
    }

    fn render_approval(&self, opened: &Opened, cx: &mut Context<Self>) -> AnyElement {
        let request = &opened.request;
        let mut part = column().child(strong(crate::localization::text(
            "data_change.request.approval_title",
        )));
        part = match &opened.state {
            None => part.child(quiet(crate::localization::text(
                "data_change.request.checking_signatures",
            ))),
            Some(Ok(state)) => part.child(text::approval(state)),
            Some(Err(error)) => {
                part.child(problem(text::refusal(error, request, self.crew.as_ref())))
            }
        };
        part = part.children(self.decision_lines(request).into_iter().map(quiet));
        if opened.path.is_none() {
            return part.into_any_element();
        }
        let mine = self
            .crew
            .as_ref()
            .and_then(|crew| crew.me.as_ref())
            .is_some_and(|me| me.public_key() == request.signed.key);
        let over = request.receipts.iter().any(|r| r.committed);
        let idle = self.busy.is_none() && !over;
        part = part.child(field(
            crate::localization::text("data_change.request.comment_label"),
            Input::new(&self.comment).disabled(!idle),
        ));
        let unseen = self.shown_body().is_some_and(|b| b.effect.unseen());
        if unseen && !mine {
            part = part
                .child(problem(if request.body.effect.unseen() {
                    crate::localization::text("data_change.request.unseen")
                } else {
                    crate::localization::text("data_change.request.unseen_masked")
                }))
                .child(
                    Checkbox::new("data-change-accept-unseen")
                        .label(crate::localization::text(
                            "data_change.request.accept_unseen",
                        ))
                        .checked(self.accept_unseen)
                        .disabled(!idle)
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.accept_unseen = *checked;
                            cx.notify();
                        })),
                );
        }
        part = part.child(
            line()
                .child(
                    Button::new("data-change-approve")
                        .label(crate::localization::text("data_change.request.approve"))
                        .success()
                        .disabled(!idle || mine || (unseen && !self.accept_unseen))
                        .on_click(cx.listener(|this, _, _, cx| this.decide(true, cx))),
                )
                .child(
                    Button::new("data-change-reject")
                        .label(crate::localization::text("data_change.request.reject"))
                        .danger()
                        .disabled(!idle)
                        .on_click(cx.listener(|this, _, _, cx| this.decide(false, cx))),
                ),
        );
        if mine {
            part = part.child(quiet(crate::localization::text(
                "data_change.request.own_request",
            )));
        }
        part.into_any_element()
    }

    fn decision_lines(&self, request: &ChangeRequest) -> Vec<String> {
        let crew = self.crew.as_ref();
        let decisions = request.decisions.iter().map(|decision| {
            let who = text::holder(&decision.signed.key, crew);
            let at = text::when(decision.at);
            let said = if decision.approved {
                crate::localization::format(
                    "data_change.request.approved_line",
                    &[("who", &who), ("time", &at)],
                )
            } else {
                crate::localization::format(
                    "data_change.request.rejected_line",
                    &[("who", &who), ("time", &at)],
                )
            };
            if decision.comment.is_empty() {
                said
            } else {
                format!("{said} — {}", text::one_line(&decision.comment))
            }
        });
        let receipts = request.receipts.iter().map(|receipt| {
            let who = text::holder(&receipt.signed.key, crew);
            let at = text::when(receipt.at);
            if receipt.committed {
                crate::localization::format(
                    "data_change.request.ran_line",
                    &[
                        ("who", &who),
                        ("time", &at),
                        ("count", &receipt.rows.to_string()),
                    ],
                )
            } else {
                crate::localization::format(
                    "data_change.request.ran_unknown_line",
                    &[("who", &who), ("time", &at)],
                )
            }
        });
        decisions.chain(receipts).collect()
    }
}
