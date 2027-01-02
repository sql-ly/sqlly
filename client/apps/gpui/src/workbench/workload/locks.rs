//! Who is blocking whom, and ending a session.

use std::time::Duration;

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::ConnectionProfile;
use sqlly_services::tool_read::ReadError;
use sqlly_services::workload::locks::{
    Link, Outcome, Report, Session, chains, end_session, read_sessions, review_script,
    session_label,
};

use super::super::kit::{self, CancelOnDrop, Load};
use super::{Page, WorkloadView, hint, notes, row_of_buttons, words};
use crate::connection::ConnectionStore;
use crate::localization::{format, text};
use crate::mutation_review::SafetyFeatures;
use crate::theme::Theme;

const REFRESH: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct LockState {
    work: Option<CancelOnDrop>,
    reading: bool,
    /// Drawn since the last read. A tab in the background is not drawn, so
    /// it stops asking the server.
    drawn: std::cell::Cell<bool>,
    ask: Option<Ask>,
    ending: Option<CancelOnDrop>,
}

/// A session the user wants to end, as it was when they chose it.
#[derive(Clone)]
struct Ask {
    session: Session,
    waiting: usize,
    /// It stopped blocking after the first question, and this is the second.
    idle: bool,
}

/// Re-read the locks while they are on screen.
pub(super) fn keep_fresh(cx: &mut Context<WorkloadView>) {
    cx.spawn(async move |this, cx| {
        loop {
            cx.background_executor().timer(REFRESH).await;
            let alive = this.update(cx, |this, cx| {
                let due = this.page == Page::Locks
                    && this.sessions.ready().is_some()
                    && !this.locks.reading
                    && this.locks.ending.is_none()
                    && this.locks.drawn.replace(false);
                if due {
                    this.read_locks(true, cx);
                }
            });
            if alive.is_err() {
                break;
            }
        }
    })
    .detach();
}

fn guards(profile: &ConnectionProfile) -> bool {
    let safety = SafetyFeatures::effective_for_profile(profile, ConnectionStore::global());
    safety.is_production || safety.selects_only() || profile.enforces_read_only()
}

impl WorkloadView {
    pub(super) fn read_locks(&mut self, by_itself: bool, cx: &mut Context<Self>) {
        let Some(target) = self.target() else { return };
        if !target.engine.has_indexes_and_locks() {
            return;
        }
        // The last answer stays up while the next one is on its way.
        if self.sessions.ready().is_none() {
            self.sessions = Load::Loading;
        }
        self.locks.reading = true;
        self.locks.work = Some(self.run_on(
            target,
            by_itself,
            cx,
            |target, cancel| async move { read_sessions(&target, &cancel).await },
            |this, result, _| {
                this.locks.reading = false;
                this.sessions = match result {
                    Ok(sessions) => Load::Ready(sessions),
                    Err(error) => Load::Error(error),
                };
            },
        ));
    }

    /// Changes on this connection go through the editor: it is production,
    /// or it only allows reads.
    fn is_guarded(&self) -> bool {
        self.profile.as_ref().is_none_or(guards)
    }

    fn end_picked(&mut self, session: Session, waiting: usize, cx: &mut Context<Self>) {
        self.notice = None;
        if self.is_guarded() {
            let script = self
                .target()
                .and_then(|target| review_script(target.engine, &session));
            match script {
                Some(script) => {
                    self.open_text(text("workbench.workload.end_title"), script, cx);
                }
                None => self.notice = Some(words::outcome(Outcome::Refused, session.id)),
            }
        } else {
            self.locks.ask = Some(Ask {
                session,
                waiting,
                idle: false,
            });
        }
        cx.notify();
    }

    fn end_confirmed(&mut self, ask: Ask, cx: &mut Context<Self>) {
        // One at a time: another one would stop the first half way.
        if self.locks.ending.is_some() || self.locks.ask.is_none() {
            return;
        }
        let Some(target) = self.target() else { return };
        self.locks.ask = None;
        // The connection may have become production since the question.
        if self.is_guarded() {
            return self.end_picked(ask.session, ask.waiting, cx);
        }
        let wanted = ask.clone();
        let running = crate::quit_question::begin_job("workbench.workload.tab_title", cx);
        self.locks.ending = Some(self.run_on(
            target,
            false,
            cx,
            move |target, cancel| {
                // Again: the sign-in may have taken minutes.
                let refused = guards(&target.profile)
                    .then(|| ReadError::Failed(text("workbench.documents.locked_read_only")));
                async move {
                    let _running = running;
                    if let Some(refused) = refused {
                        return Err(refused);
                    }
                    Ok(end_session(
                        &target,
                        &wanted.session,
                        wanted.waiting > 0,
                        wanted.idle,
                        &cancel,
                    )
                    .await)
                }
            },
            move |this, report, cx| {
                this.locks.ending = None;
                let id = ask.session.id;
                let Report {
                    result,
                    unrecorded,
                    unsure,
                } = report.unwrap_or_else(|error| Report {
                    result: Err(error),
                    unrecorded: None,
                    unsure: false,
                });
                if result == Ok(Outcome::NoLongerBlocking) {
                    this.locks.ask = Some(Ask { idle: true, ..ask });
                }
                this.notice = Some(words::ended(&result, unrecorded, unsure, id));
                this.read_locks(false, cx);
            },
        ));
        cx.notify();
    }

    pub(super) fn render_locks(&self, cx: &mut Context<Self>) -> AnyElement {
        self.locks.drawn.set(true);
        if self
            .target()
            .is_some_and(|target| !target.engine.has_indexes_and_locks())
        {
            return hint("workbench.workload.locks_unsupported");
        }
        let sessions = match &self.sessions {
            Load::Idle => return hint("workbench.workload.locks_hint"),
            Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(sessions) => sessions,
        };
        let links = chains(sessions);
        let guarded = self.is_guarded();
        let rows: Vec<AnyElement> = links
            .iter()
            .enumerate()
            .map(|(index, link)| {
                let session = sessions.iter().find(|s| s.id == link.id);
                self.render_link(index, link, session, guarded, cx)
            })
            .collect();
        let mut lines = vec![format(
            "workbench.workload.locks_sessions",
            &[("count", sessions.len())],
        )];
        if guarded {
            lines.push(text("workbench.workload.locks_guarded"));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(6.0)))
            .children(self.locks.ask.clone().map(|ask| self.render_end(ask, cx)))
            .when(links.is_empty(), |d| {
                d.child(text("workbench.workload.locks_none"))
            })
            .children(rows)
            .child(notes(lines))
            .into_any_element()
    }

    fn render_link(
        &self,
        index: usize,
        link: &Link,
        session: Option<&Session>,
        guarded: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let s = Theme::scaled;
        let mut facts: Vec<String> = Vec::new();
        let mut statement = None;
        if let Some(session) = session {
            facts.extend(session.user.clone());
            facts.extend(session.program.clone());
            facts.extend(session.host.clone());
            facts.extend(session.database.clone());
            facts.extend(session.state.clone());
            facts.extend(session.wait.clone());
            facts.extend(
                session
                    .seconds
                    .map(|n| format("workbench.workload.seconds", &[("count", n)])),
            );
            statement = session.statement.clone();
        } else {
            facts.push(text("workbench.workload.session_unlisted"));
        }
        let mut heading = format(
            "workbench.workload.session",
            &[("session", session_label(link.id))],
        );
        if link.waiting > 0 {
            heading = format!(
                "{heading} · {}",
                format("workbench.workload.blocks", &[("count", link.waiting)])
            );
        }
        if link.cycle {
            heading = format!("{heading} · {}", text("workbench.workload.deadlock"));
        }
        let statement: Option<String> = statement.map(|sql| {
            let line = sql.split_whitespace().collect::<Vec<_>>().join(" ");
            line.chars().take(300).collect()
        });
        let can_end = session.is_some_and(|session| session.token.is_some());
        let picked = session.cloned();
        let waiting = link.waiting;
        let button = Button::new(("workload-end", index))
            .small()
            .label(text(if guarded {
                "workbench.workload.open_end_script"
            } else {
                "workbench.workload.end_session"
            }))
            .disabled(!can_end || self.locks.ending.is_some())
            .when(!can_end, |button| {
                button.tooltip(text("workbench.workload.end_unknown_identity"))
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                if let Some(session) = picked.clone() {
                    this.end_picked(session, waiting, cx);
                }
            }));
        div()
            .ml(px(s(20.0 * link.depth.min(12) as f32)))
            .p(px(s(8.0)))
            .rounded(px(s(5.0)))
            .border_1()
            .border_color(if link.depth == 0 {
                Theme::warning()
            } else {
                Theme::border()
            })
            .flex()
            .flex_row()
            .items_start()
            .gap(px(s(8.0)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap(px(s(2.0)))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(heading))
                    .child(
                        div()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(facts.join(" · ")),
                    )
                    .children(statement.map(|sql| {
                        div()
                            .whitespace_normal()
                            .font_family(Theme::editor_font_family())
                            .text_size(px(Theme::font_size_ratio(0.9)))
                            .child(sql)
                    })),
            )
            .child(div().flex_shrink_0().child(button))
            .into_any_element()
    }

    fn render_end(&self, ask: Ask, cx: &mut Context<Self>) -> AnyElement {
        let connection = self
            .profile
            .as_ref()
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let user = ask
            .session
            .user
            .clone()
            .unwrap_or_else(|| text("workbench.workload.unknown_user"));
        let question_text = format(
            if ask.idle {
                "workbench.workload.end_question_idle"
            } else {
                "workbench.workload.end_question"
            },
            &[
                ("session", ask.session.id.to_string()),
                ("user", user),
                ("connection", connection),
            ],
        );
        let buttons = row_of_buttons()
            .child(
                Button::new("workload-end-confirm")
                    .small()
                    .danger()
                    .label(text("workbench.workload.end_session"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.end_confirmed(ask.clone(), cx);
                    })),
            )
            .child(
                Button::new("workload-end-cancel")
                    .small()
                    .label(text("workbench.workload.cancel"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.locks.ask = None;
                        cx.notify();
                    })),
            );
        question(question_text, buttons)
    }
}

/// A question the user must answer before anything is sent.
pub(super) fn question(question: String, buttons: Div) -> AnyElement {
    let s = Theme::scaled;
    div()
        .p(px(s(10.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(Theme::warning())
        .bg(Theme::warning().opacity(0.08))
        .flex()
        .flex_col()
        .gap(px(s(8.0)))
        .child(div().whitespace_normal().child(question))
        .child(buttons)
        .into_any_element()
}
