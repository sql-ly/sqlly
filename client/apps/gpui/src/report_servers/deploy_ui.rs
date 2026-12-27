//! Copy, import and deployment: the open server or folder onto any number of
//! saved servers.

use super::*;

impl ReportServersView {
    fn source_is(&self, id: &str) -> bool {
        self.place == Some(PlaceRef::Server(id.to_owned()))
    }

    /// Copying a server onto itself only makes sense into another folder.
    fn onto_itself(&self, cx: &App) -> bool {
        self.target_folder
            .read(cx)
            .value()
            .trim()
            .trim_matches('/')
            .is_empty()
            && self.targets.iter().any(|id| self.source_is(id))
    }

    pub(super) fn make_plan(&mut self, cx: &mut Context<Self>) {
        let Some(opened) = self.opened.clone() else {
            return;
        };
        if self.onto_itself(cx) {
            self.notice = Some(Notice {
                problem: true,
                text: t("report_servers.deploy.onto_itself"),
            });
            cx.notify();
            return;
        }
        let mut options = self.transfer_options();
        options.target_folder = self.target_folder.read(cx).value().trim().to_owned();
        options.policy = self.policy;
        options.overwrite_data_sources =
            self.overwrite_data_sources && self.policy == OverwritePolicy::Overwrite;
        options.parameters = self.parameters;
        options.enable_subscriptions = self.enable_subscriptions && self.subscriptions;
        self.reload_profiles();
        let profiles: Vec<ServerProfile> = self
            .profiles
            .iter()
            .filter(|p| self.targets.contains(&p.id))
            .cloned()
            .collect();
        let saved = self.saved.clone();
        self.start(
            t("report_servers.jobs.planning"),
            false,
            cx,
            move |reporter| work::prepare(opened, options, profiles, saved, reporter),
            |this, result, _| this.planned(result),
        );
    }

    pub(super) fn planned(&mut self, result: sqlly_ssrs::Result<Prepared>) {
        match result {
            Ok(prepared) => {
                self.confirmed.clear();
                self.transfer = Transfer::Review(Arc::new(prepared));
                self.touch();
            }
            Err(error) => self.fail(&error),
        }
    }

    pub(super) fn render_deploy(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.mapping.is_some() {
            return self.render_mapping(window, cx);
        }
        match &self.transfer {
            Transfer::Setup => self.render_setup(cx),
            Transfer::Review(prepared) => self.render_review(prepared, cx),
            Transfer::Done(prepared, finished) => self.render_done(prepared, finished, cx),
        }
    }

    /// Runs that were stopped, failed in part, or lost their window.
    pub(super) fn render_unfinished(&self, cx: &mut Context<Self>) -> Option<Div> {
        let runs = self.unfinished.iter().enumerate().map(|(ix, run)| {
            let (record, forgotten) = (run.record.clone(), run.record.clone());
            row()
                .child(div().whitespace_normal().child(tf(
                    "report_servers.unfinished.run",
                    &[
                        ("source", run.source.clone()),
                        ("targets", run.targets.join(", ")),
                    ],
                )))
                .child(
                    Button::new(("report-finish-run", ix))
                        .small()
                        .outline()
                        .disabled(self.busy())
                        .label(t("report_servers.unfinished.plan_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.finish_run(record.clone(), cx);
                        })),
                )
                .child(
                    Button::new(("report-forget-run", ix))
                        .small()
                        .outline()
                        .disabled(self.busy())
                        .label(t("report_servers.unfinished.forget_button"))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.forget_run(&forgotten, cx);
                        })),
                )
        });
        (!self.unfinished.is_empty()).then(|| {
            div()
                .flex()
                .flex_col()
                .gap(s(6.0))
                .child(heading(t("report_servers.unfinished.title")))
                .child(hint(t("report_servers.unfinished.body")))
                .children(runs)
        })
    }

    fn render_setup(&self, cx: &mut Context<Self>) -> AnyElement {
        let targets: Vec<Div> = self
            .profiles
            .iter()
            .enumerate()
            .map(|(ix, profile)| {
                let id = profile.id.clone();
                let map = profile.id.clone();
                row()
                    .child(
                        Checkbox::new(("report-target", ix))
                            .checked(self.targets.contains(&profile.id))
                            .label(profile.name.clone())
                            .on_click(cx.listener(move |this, on: &bool, _, cx| {
                                if *on {
                                    this.targets.insert(id.clone());
                                } else {
                                    this.targets.remove(&id);
                                }
                                cx.notify();
                            })),
                    )
                    .child(crate::notebook::connection::environment_badge(
                        profile.environment,
                    ))
                    .when(self.source_is(&profile.id), |d| {
                        d.child(
                            div()
                                .text_color(Theme::text_dim())
                                .text_sm()
                                .child(t("report_servers.deploy.is_source")),
                        )
                    })
                    .child(
                        Button::new(("report-target-map", ix))
                            .xsmall()
                            .outline()
                            .label(t("report_servers.deploy.data_sources_button"))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.edit_mapping(&map, None, window, cx);
                            })),
                    )
            })
            .collect();
        let view = cx.entity();
        let policy = crate::segmented::segmented_control(
            "report-policy",
            [
                (
                    OverwritePolicy::Skip,
                    t("report_servers.deploy.policy_keep"),
                ),
                (
                    OverwritePolicy::Overwrite,
                    t("report_servers.deploy.policy_replace"),
                ),
            ],
            self.policy,
            move |policy, _, app| {
                view.update(app, |this, cx| {
                    this.policy = policy;
                    cx.notify();
                });
            },
        );
        let replacing = self.policy == OverwritePolicy::Overwrite;
        div()
            .size_full()
            .overflow_y_scrollbar()
            .child(
                page()
                    .children(self.render_unfinished(cx))
                    .child(hint(t("report_servers.deploy.intro")))
                    .child(heading(t("report_servers.deploy.what_heading")))
                    .child(self.render_what(cx))
                    .child(toggle(
                        "report-parameters",
                        t("report_servers.deploy.parameters_checkbox"),
                        self.parameters,
                        false,
                        cx,
                        |this, on| this.parameters = on,
                    ))
                    .child(toggle(
                        "report-enable-subscriptions",
                        t("report_servers.deploy.enable_subscriptions_checkbox"),
                        self.enable_subscriptions,
                        !self.subscriptions,
                        cx,
                        |this, on| this.enable_subscriptions = on,
                    ))
                    .child(heading(t("report_servers.deploy.targets_heading")))
                    .when(self.profiles.is_empty(), |d| {
                        d.child(hint(t("report_servers.deploy.no_targets")))
                    })
                    .child(div().flex().flex_col().gap(s(4.0)).children(targets))
                    .child(field(
                        t("report_servers.deploy.folder_label"),
                        &self.target_folder,
                    ))
                    .child(heading(t("report_servers.deploy.existing_heading")))
                    .child(row().child(policy))
                    .child(toggle(
                        "report-overwrite-sources",
                        t("report_servers.deploy.overwrite_sources_checkbox"),
                        self.overwrite_data_sources,
                        !replacing,
                        cx,
                        |this, on| this.overwrite_data_sources = on,
                    ))
                    .child(toggle(
                        "report-stop-on-error",
                        t("report_servers.deploy.stop_on_error_checkbox"),
                        self.stop_on_error,
                        false,
                        cx,
                        |this, on| this.stop_on_error = on,
                    ))
                    .child(
                        row()
                            .child(
                                Button::new("report-plan")
                                    .small()
                                    .primary()
                                    .disabled(
                                        self.busy()
                                            || self.targets.is_empty()
                                            || self.scope.is_empty(),
                                    )
                                    .label(t("report_servers.deploy.plan_button"))
                                    .on_click(cx.listener(|this, _, _, cx| this.make_plan(cx))),
                            )
                            .child(hint(t("report_servers.deploy.plan_hint"))),
                    ),
            )
            .into_any_element()
    }
}
