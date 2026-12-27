//! The plan before anything is written, and what happened after.

use sqlly_ssrs::deploy::Outcome;
use sqlly_ssrs::plan::Action;

use super::export_ui::{render_left_out, render_logins, render_sources};
use super::work::Target;
use super::*;

impl ReportServersView {
    pub(super) fn write(&mut self, prepared: Arc<Prepared>, cx: &mut Context<Self>) {
        // Checked again here: the button is only a picture of this.
        if !self.may_write(&prepared) || self.busy() {
            return;
        }
        let confirmed = self.confirmed.clone();
        let stop = self.stop_on_error;
        let plans = prepared.clone();
        self.start(
            t("report_servers.jobs.writing"),
            true,
            cx,
            move |reporter| work::write(plans, confirmed, stop, reporter),
            move |this, finished, _| {
                match finished {
                    Ok(finished) => {
                        this.transfer = Transfer::Done(prepared, Arc::new(finished));
                        this.confirmed.clear();
                        this.touch();
                    }
                    Err(error) => this.fail(&error),
                }
                this.unfinished = work::unfinished(&this.saved.store);
            },
        );
    }

    /// Something to do, and every production server ticked.
    pub(super) fn may_write(&self, prepared: &Prepared) -> bool {
        prepared.has_writes()
            && prepared
                .writable()
                .all(|t| !t.profile.is_production() || self.confirmed.contains(&t.profile.id))
    }

    /// Plans what an earlier run left undone.
    pub(super) fn finish_run(&mut self, record: PathBuf, cx: &mut Context<Self>) {
        let saved = self.saved.clone();
        self.start(
            t("report_servers.jobs.planning"),
            false,
            cx,
            move |reporter| work::resume(record, saved, reporter),
            |this, result, _| this.planned(result),
        );
    }

    pub(super) fn forget_run(&mut self, record: &std::path::Path, cx: &mut Context<Self>) {
        if let Err(error) = work::forget(record) {
            self.fail(&error);
        }
        self.unfinished = work::unfinished(&self.saved.store);
        cx.notify();
    }

    fn back_to_setup(&self, cx: &mut Context<Self>) -> Button {
        Button::new("report-back")
            .small()
            .outline()
            .disabled(self.busy())
            .label(t("report_servers.review.back_button"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.transfer = Transfer::Setup;
                this.unfinished = work::unfinished(&this.saved.store);
                cx.notify();
            }))
    }

    fn render_target_plan(&self, ix: usize, target: &Target, cx: &mut Context<Self>) -> Div {
        let id = target.profile.id.clone();
        let head = row()
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(target.profile.name.clone()),
            )
            .child(crate::notebook::connection::environment_badge(
                target.profile.environment,
            ));
        let plan = match &target.plan {
            Err(error) => {
                return div().child(head).child(
                    div()
                        .text_color(Theme::error())
                        .child(rows::sentence(&say(&error.text()))),
                );
            }
            Ok(plan) => plan,
        };
        let counts = rows::tally(
            [
                Action::Create,
                Action::Update,
                Action::Unchanged,
                Action::Skip,
                Action::Conflict,
            ]
            .map(|a| (rows::action(a), plan.count(a))),
        );
        let logins = plan.missing_logins.iter().enumerate().map(|(n, login)| {
            let (id, key) = (target.profile.id.clone(), login.key.clone());
            row()
                .child(div().child(login.key.to_string()))
                .child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(login.user_name.clone().unwrap_or_default()),
                )
                .child(
                    Button::new(("report-enter-login", ix * 10_000 + n))
                        .xsmall()
                        .outline()
                        .disabled(self.busy())
                        .label(t("report_servers.review.enter_login_button"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.edit_mapping(&id, Some(key.clone()), window, cx);
                        })),
                )
        });
        div()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .child(head.child(div().text_color(Theme::text_dim()).child(counts)))
            .when(target.profile.is_production() && plan.has_writes(), |d| {
                d.child(
                    row().child(
                        Checkbox::new(("report-confirm-production", ix))
                            .checked(self.confirmed.contains(&id))
                            .label(tf(
                                "report_servers.review.confirm_production_checkbox",
                                &[("name", target.profile.name.as_str())],
                            ))
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                if *on {
                                    this.confirmed.insert(id.clone());
                                } else {
                                    this.confirmed.remove(&id);
                                }
                                cx.notify();
                            })),
                    ),
                )
            })
            .when(!plan.missing_logins.is_empty(), |d| {
                d.child(
                    div()
                        .text_color(Theme::warning())
                        .child(t("report_servers.review.logins_heading")),
                )
                .children(logins)
            })
    }

    pub(super) fn render_review(
        &self,
        prepared: &Arc<Prepared>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let servers = prepared.writable().count();
        let mut left_behind: Vec<String> = Vec::new();
        for target in prepared.writable() {
            for line in target.plan.iter().flat_map(|p| &p.not_carried) {
                let line = say(line);
                if !left_behind.contains(&line) {
                    left_behind.push(line);
                }
            }
        }
        let plans = prepared.clone();
        let staged = &prepared.staged.report;
        let title = if self.job.as_ref().is_some_and(|j| j.writes) {
            "report_servers.jobs.writing"
        } else {
            "report_servers.review.title"
        };
        let head = page()
            .child(heading(t(title)))
            .child(hint(tf(
                "report_servers.review.source",
                &[("source", prepared.source.to_string())],
            )))
            .children(render_left_out(staged))
            .children(render_other_servers(prepared))
            .children(
                prepared
                    .targets
                    .iter()
                    .enumerate()
                    .map(|(ix, target)| self.render_target_plan(ix, target, cx)),
            )
            .when(!left_behind.is_empty(), |d| {
                d.child(heading(t("report_servers.review.not_carried_heading")))
                    .children(left_behind.into_iter().map(crate::dialog::bullet_item))
            });
        let actions = row()
            .child(
                Button::new("report-write")
                    .small()
                    .primary()
                    .disabled(!self.may_write(prepared) || self.busy())
                    .label(if servers == 1 {
                        t("report_servers.review.write_one_button")
                    } else {
                        tf(
                            "report_servers.review.write_many_button",
                            &[("count", count(servers))],
                        )
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.write(plans.clone(), cx);
                    })),
            )
            .child(self.back_to_setup(cx))
            .when(servers == 0, |d| {
                d.child(hint(t("report_servers.review.nothing_to_write")))
            });
        split(
            head,
            actions,
            self.grid(&self.grids.review, || rows::plan(prepared), cx),
        )
    }

    pub(super) fn render_done(
        &self,
        prepared: &Arc<Prepared>,
        finished: &Arc<Finished>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let staged = &prepared.staged.report;
        let written = &finished.servers;
        let servers = written.iter().enumerate().map(|(ix, w)| {
            let result = &w.result;
            let counts = rows::tally(
                [
                    Outcome::Created,
                    Outcome::Updated,
                    Outcome::Partial,
                    Outcome::Unknown,
                    Outcome::Unchanged,
                    Outcome::Skipped,
                    Outcome::Conflict,
                    Outcome::Failed,
                    Outcome::NotRun,
                ]
                .map(|o| (rows::outcome(o), result.count(o))),
            );
            let clean = result.is_clean();
            div()
                .flex()
                .flex_col()
                .gap(s(4.0))
                .child(
                    row()
                        .child(
                            div()
                                .font_weight(FontWeight::SEMIBOLD)
                                .child(w.profile.name.clone()),
                        )
                        .child(
                            div()
                                .text_color(if clean {
                                    Theme::success()
                                } else {
                                    Theme::error()
                                })
                                .child(if clean {
                                    t("report_servers.results.server_done")
                                } else {
                                    t("report_servers.results.server_unfinished")
                                }),
                        )
                        .child(div().text_color(Theme::text_dim()).child(counts)),
                )
                .children(result.error.as_ref().map(|e| {
                    div()
                        .text_color(Theme::error())
                        .child(rows::sentence(&say(e)))
                }))
                .children(result.backup.clone().map(|folder| {
                    row()
                        .child(div().text_color(Theme::text_dim()).child(tf(
                            "report_servers.results.backup",
                            &[("folder", folder.display().to_string())],
                        )))
                        .child(
                            Button::new(("report-show-backup", ix))
                                .xsmall()
                                .outline()
                                .label(t("report_servers.results.show_backup_button"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.show_folder(&folder);
                                    cx.notify();
                                })),
                        )
                }))
                .children(render_sources(
                    t("report_servers.results.backup_lacks_heading"),
                    result.backup_lacks.iter(),
                ))
                .children(render_logins(
                    t("report_servers.results.logins_heading"),
                    &result.missing_logins,
                ))
        });
        let head = page()
            .child(heading(t("report_servers.results.title")))
            .children(finished.not_recorded.as_ref().map(|why| {
                div().text_color(Theme::error()).child(tf(
                    "report_servers.results.not_recorded",
                    &[("detail", say(why))],
                ))
            }))
            .children(render_left_out(staged))
            .children(render_other_servers(prepared))
            .children(servers);
        let actions = row()
            .when_some(finished.record.clone(), |d, record| {
                d.child(
                    Button::new("report-retry")
                        .small()
                        .primary()
                        .disabled(self.busy())
                        .label(t("report_servers.results.retry_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.finish_run(record.clone(), cx);
                        })),
                )
            })
            .child(self.back_to_setup(cx));
        split(
            head,
            actions,
            self.grid(&self.grids.review, || rows::results(written), cx),
        )
    }
}

/// Servers of an earlier run that cannot be finished now.
fn render_other_servers(prepared: &Prepared) -> impl Iterator<Item = Div> {
    prepared.left_out.iter().map(|(name, why)| {
        let name = div().font_weight(FontWeight::SEMIBOLD).child(name.clone());
        div().child(row().child(name)).child(
            div()
                .text_color(Theme::error())
                .child(rows::sentence(&say(why))),
        )
    })
}

/// A summary that scrolls, the buttons that stay in sight however many
/// servers there are, and a grid that keeps its room.
fn split(head: Div, actions: Div, grid: AnyElement) -> AnyElement {
    div()
        .size_full()
        .flex()
        .flex_col()
        .child(
            div()
                .flex_none()
                .max_h(gpui::relative(0.6))
                .child(div().max_h(s(420.0)).overflow_y_scrollbar().child(head)),
        )
        .child(actions.flex_none().px(s(16.0)).pb(s(12.0)))
        .child(grid)
        .into_any_element()
}
