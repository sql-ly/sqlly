//! Retry, promote, remove and drain: ask with the target and the effect in
//! words, then run the library's own script, or hand it over as a script.

use chrono::Utc;
use gpui::prelude::*;
use gpui::{AnyElement, Context, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::ConnectionProfile;
use sqlly_intel::query::safety::Instant;
use sqlly_services::audit_trail::AuditAction;
use sqlly_services::query::recorded_by_caller;
use sqlly_services::redis_queues::{self as rq, Action, Cmd, Library, Outcome, Port as _, Refusal};
use sqlly_services::tool_read::ReadError;

use super::super::kit::{self, CancelOnDrop};
use super::{QueuesView, audit, labels, note, queue_name, row, warning};
use crate::connection::ConnectionStore;
use crate::localization::{count, format, text};
use crate::mutation_review::{SafetyFeatures, apply_inherited_execution_policy};
use crate::theme::Theme;

/// A change waiting for its yes.
struct Ask {
    action: Action,
    jobs: usize,
    commands: Vec<Cmd>,
    /// The commands hold the jobs' own data, so they may not become a script:
    /// a tab's text is saved and its history kept, unmasked.
    holds_values: bool,
}

struct Done {
    action: Action,
    outcomes: Vec<Outcome>,
    asked: usize,
    /// Why it stopped before the last job.
    error: Option<ReadError>,
    /// The job it stopped at was sent, so it may have changed after all.
    unsure: bool,
}

#[derive(Default)]
pub(super) struct Change {
    ask: Option<Ask>,
    refused: Option<Refusal>,
    audit_error: Option<String>,
    running: Option<CancelOnDrop>,
    done: Option<Done>,
}

impl Change {
    /// Forget everything, except a change that is on its way.
    pub(super) fn reset(&mut self) {
        self.withdraw();
        self.done = None;
    }

    pub(super) fn withdraw(&mut self) {
        self.ask = None;
        self.refused = None;
        self.audit_error = None;
    }
}

/// Why this connection may not be written to from here.
fn block_reason(
    profile: &ConnectionProfile,
    replica: bool,
    store: &ConnectionStore,
) -> Option<String> {
    if replica {
        return Some(text("workbench.queues.replica"));
    }
    let safety = SafetyFeatures::effective_for_profile(profile, store);
    if safety.use_outer_transaction_rollback_scope || profile.auto_wrap_rollback {
        return Some(text("workbench.queues.blocked_rollback"));
    }
    if safety.require_approved_changes && !safety.only_allow_select {
        return Some(crate::mutation_review::approved_changes_refusal());
    }
    crate::redis_bulk::write_block_reason(
        profile.enforces_read_only() || safety.selects_only(),
        safety.production_guard().decide(None, Instant::now()),
    )
}

fn effect(library: Library, action: Action) -> String {
    text(match (action, library) {
        (Action::Retry, Library::Sidekiq) => "workbench.queues.effect_retry_sidekiq",
        (Action::Retry, _) => "workbench.queues.effect_retry",
        (Action::Promote, Library::Sidekiq) => "workbench.queues.effect_promote_sidekiq",
        (Action::Promote, _) => "workbench.queues.effect_promote",
        (Action::Remove, Library::BullMq) => "workbench.queues.effect_remove_bullmq",
        (Action::Remove, _) => "workbench.queues.effect_remove",
        (Action::Drain, Library::BullMq) => "workbench.queues.effect_drain_bullmq",
        (Action::Drain, _) => "workbench.queues.effect_drain",
    })
}

impl QueuesView {
    fn ask(&mut self, action: Action, cx: &mut Context<Self>) {
        self.change.reset();
        let (Some(at), Some(state)) = (self.queue.clone(), self.state) else {
            return;
        };
        let jobs = if action == Action::Drain {
            Vec::new()
        } else {
            self.selected_jobs(cx)
        };
        let version = self.open_queue().and_then(|queue| queue.version.clone());
        match rq::plan(&at, version.as_deref(), state, action, &jobs, Utc::now()) {
            Ok(commands) => {
                self.change.ask = Some(Ask {
                    action,
                    jobs: jobs.len(),
                    commands,
                    holds_values: jobs.iter().any(rq::Job::named_by_its_text),
                });
            }
            Err(why) => self.change.refused = Some(why),
        }
        cx.notify();
    }

    fn open_script(&mut self, cx: &mut Context<Self>) {
        let (Some(ask), Some(profile), Some(at)) =
            (self.change.ask.take(), &self.profile, &self.queue)
        else {
            return;
        };
        if ask.holds_values {
            return;
        }
        let title = format!("{} {}", labels::action(ask.action), queue_name(at));
        self.ctx
            .open_query(profile, title, rq::script(&ask.commands), cx);
        cx.notify();
    }

    fn run_change(&mut self, cx: &mut Context<Self>) {
        if self.change.running.is_some() {
            return;
        }
        let (Some(profile), Some(at)) = (self.profile.clone(), self.queue.clone()) else {
            return;
        };
        let replica = self.found.ready().is_some_and(|found| found.replica);
        // The policy can have changed since the buttons were painted.
        if block_reason(&profile, replica, ConnectionStore::global()).is_some() {
            cx.notify();
            return;
        }
        let Some(ask) = self.change.ask.take() else {
            return;
        };
        let subject = format!(
            "{} queue {}: {:?}",
            at.library.name(),
            at.title(),
            ask.action
        );
        let rows = (ask.action != Action::Drain).then_some(ask.jobs as u64);
        if let Err(error) = audit(AuditAction::Approval, &profile, subject, rows) {
            self.change.audit_error = Some(error);
            cx.notify();
            return;
        }
        let ctx = self.ctx.clone();
        let (action, commands) = (ask.action, ask.commands);
        let asked = commands.len();
        let changed = at.clone();
        let running = crate::quit_question::begin_job("workbench.queues.tab_title", cx);
        self.change.running = Some(kit::run_signed(
            &self.ctx,
            [profile.clone()],
            cx,
            move |[mut guarded], cancel| {
                let store = ConnectionStore::global();
                // Again: the sign-in may have taken minutes.
                let refused = block_reason(&guarded, replica, store);
                apply_inherited_execution_policy(&mut guarded, store, None, Instant::now());
                // The change as a whole is on record already.
                let port = rq::RedisPort::new(
                    recorded_by_caller(&ctx.services(&guarded).queries),
                    guarded.clone(),
                    cancel,
                );
                async move {
                    let _running = running;
                    if let Some(refused) = refused {
                        return Err(ReadError::Failed(refused));
                    }
                    let mut outcomes = Vec::new();
                    // One job at a time, so an error leaves a true count.
                    for command in &commands {
                        match port.change(std::slice::from_ref(command)).await {
                            Ok(replies) => outcomes.extend(rq::outcomes(&at, action, &replies)),
                            Err(error) => return Ok((outcomes, Some(error))),
                        }
                    }
                    Ok((outcomes, None))
                }
            },
            move |this: &mut Self, result, cx| {
                this.change.running = None;
                // Without a result, nothing was sent.
                let unsure = matches!(result, Ok((_, Some(_))));
                let (outcomes, error) = result.unwrap_or_else(|e| (Vec::new(), Some(e)));
                // The person may have opened another queue meanwhile, or one of
                // the same name on another connection.
                let still_here = this
                    .profile
                    .as_ref()
                    .is_some_and(|open| super::same_place(open, &profile));
                if still_here && this.queue.as_ref() == Some(&changed) {
                    this.load_page(cx);
                    this.change.done = Some(Done {
                        action,
                        outcomes,
                        asked,
                        error,
                        unsure,
                    });
                }
                this.recount(cx);
            },
        ));
        cx.notify();
    }

    pub(super) fn render_change(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let (Some(profile), Some(at), Some(state)) =
            (&self.profile, self.queue.as_ref(), self.state)
        else {
            return div().into_any_element();
        };
        let picked = self.selected_jobs(cx).len();
        let running = self.change.running.is_some();
        let offered: Vec<Action> = [
            Action::Retry,
            Action::Promote,
            Action::Remove,
            Action::Drain,
        ]
        .into_iter()
        .filter(|action| rq::refusal(at, state, *action).is_none())
        .collect();
        // What people look for here and why it is missing.
        let missing = [
            Action::Retry,
            Action::Promote,
            Action::Remove,
            Action::Drain,
        ]
        .into_iter()
        .filter_map(|action| rq::refusal(at, state, action))
        .find(|why| *why != Refusal::NotHere);
        let buttons = offered.into_iter().enumerate().map(|(i, action)| {
            let button = Button::new(("queues-action", i))
                .label(labels::action(action))
                .small()
                .disabled(running || (action != Action::Drain && picked == 0))
                .on_click(cx.listener(move |this, _, _, cx| this.ask(action, cx)));
            if matches!(action, Action::Remove | Action::Drain) {
                button.danger()
            } else {
                button
            }
        });
        let buttons = buttons.collect::<Vec<_>>();
        let replica = self.found.ready().is_some_and(|found| found.replica);
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(row().children(buttons).when(picked > 0, |d| {
                d.child(note(format(
                    "workbench.queues.selected",
                    &[("count", count(picked))],
                )))
            }))
            .children(missing.map(|why| note(labels::refusal(why))))
            .children(self.change.refused.map(|why| warning(labels::refusal(why))))
            .children(
                self.change.audit_error.as_ref().map(|error| {
                    warning(format("workbench.queues.audit_failed", &[("error", error)]))
                }),
            )
            .children(self.change.ask.as_ref().map(|ask| {
                let blocked = block_reason(profile, replica, ConnectionStore::global());
                let values = [
                    ("queue", queue_name(at)),
                    ("connection", super::label(profile)),
                    ("count", count(ask.jobs)),
                ];
                let question = match ask.action {
                    Action::Retry => format("workbench.queues.ask_retry", &values),
                    Action::Promote => format("workbench.queues.ask_promote", &values),
                    Action::Remove => format("workbench.queues.ask_remove", &values),
                    Action::Drain => format("workbench.queues.ask_drain", &values[..2]),
                };
                let run = Button::new("queues-run")
                    .label(labels::action(ask.action))
                    .small()
                    .disabled(blocked.is_some())
                    .on_click(cx.listener(|this, _, _, cx| this.run_change(cx)));
                div()
                    .flex()
                    .flex_col()
                    .gap(px(s(6.0)))
                    .p(px(s(10.0)))
                    .rounded(px(s(6.0)))
                    .border_1()
                    .border_color(Theme::warning())
                    .child(question)
                    .child(note(effect(at.library, ask.action)))
                    .children(blocked.map(warning))
                    .when(ask.holds_values, |d| {
                        d.child(note(text("workbench.queues.script_has_values")))
                    })
                    .child(
                        row()
                            .child(if matches!(ask.action, Action::Remove | Action::Drain) {
                                run.danger()
                            } else {
                                run.primary()
                            })
                            .child(
                                Button::new("queues-script")
                                    .label(text("workbench.queues.open_script"))
                                    .small()
                                    .disabled(ask.holds_values)
                                    .on_click(cx.listener(|this, _, _, cx| this.open_script(cx))),
                            )
                            .child(
                                Button::new("queues-cancel")
                                    .label(text("workbench.queues.cancel"))
                                    .small()
                                    .ghost()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.change.withdraw();
                                        cx.notify();
                                    })),
                            ),
                    )
            }))
            .when(running, |d| d.child(kit::loading()))
            .children(self.change.done.as_ref().map(render_done))
            .into_any_element()
    }
}

fn render_done(done: &Done) -> AnyElement {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .children(tally(&done.outcomes).into_iter().map(|(outcome, n)| {
            if outcome != Outcome::Done {
                warning(labels::outcome(outcome, n))
            } else if done.action == Action::Drain {
                div()
                    .text_color(Theme::success())
                    .child(text("workbench.queues.drained"))
            } else {
                div()
                    .text_color(Theme::success())
                    .child(labels::outcome(outcome, n))
            }
        }))
        .children(done.error.as_ref().map(|error| {
            div()
                .flex()
                .flex_col()
                .child(warning(format(
                    "workbench.queues.stopped_early",
                    &[
                        ("done", count(done.outcomes.len())),
                        ("total", count(done.asked)),
                    ],
                )))
                .child(kit::error_block(error))
                .when(done.unsure, |d| {
                    d.child(warning(text("workbench.queues.stopped_unsure")))
                })
        }))
        .into_any_element()
}

/// How many jobs ended each way, in the order they first came up.
fn tally(outcomes: &[Outcome]) -> Vec<(Outcome, usize)> {
    let mut tally: Vec<(Outcome, usize)> = Vec::new();
    for outcome in outcomes {
        match tally.iter_mut().find(|(have, _)| have == outcome) {
            Some((_, n)) => *n += 1,
            None => tally.push((*outcome, 1)),
        }
    }
    tally
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcomes_are_counted_apart() {
        assert_eq!(
            tally(&[Outcome::Done, Outcome::Locked, Outcome::Done]),
            [(Outcome::Done, 2), (Outcome::Locked, 1)]
        );
    }

    #[test]
    fn a_replica_is_never_written_to() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConnectionStore::from_path(dir.path().join("connections.json"));
        let mut profile = ConnectionProfile::sql_login(
            "r",
            "cache.example.com",
            "u",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: "p".into(),
            },
        );
        profile.enforce_read_only = false;
        assert!(block_reason(&profile, true, &store).is_some());
        profile.enforce_read_only = true;
        assert!(block_reason(&profile, false, &store).is_some());
    }
}
