//! What the execution log says: used, failing and never run.

use sqlly_ssrs::usage::{DEFAULT_DATABASE, retention_query, unused, usage_query};

use super::*;

impl ReportServersView {
    fn usage_choice(&self, cx: &App) -> Option<(String, String)> {
        let saved = self.opened.as_ref().and_then(|o| o.place.profile());
        let connection = self
            .usage_connection
            .read(cx)
            .selected_value()
            .cloned()
            .or_else(|| saved.and_then(|p| p.usage_connection.clone()))
            .filter(|name| self.connections.contains(name))?;
        let mut database = self.usage_database.read(cx).value().trim().to_owned();
        if database.is_empty() {
            database = DEFAULT_DATABASE.to_owned();
        }
        Some((connection, database))
    }

    fn read_usage(&mut self, cx: &mut Context<Self>) {
        let Some((connection, database)) = self.usage_choice(cx) else {
            return;
        };
        // Remembered with the server, so the CLI and the next time know it.
        if let Some(profile) = self.opened.as_ref().and_then(|o| o.place.profile())
            && let Ok(mut profile) = self.saved.store.find(&profile.id)
            && (profile.usage_connection.as_ref() != Some(&connection)
                || profile
                    .usage_database
                    .as_deref()
                    .unwrap_or(DEFAULT_DATABASE)
                    != database)
        {
            profile.usage_connection = Some(connection.clone());
            profile.usage_database = Some(database.clone());
            if let Err(error) = self.saved.store.save(&profile) {
                self.fail(&error);
                cx.notify();
                return;
            }
            self.reload_profiles();
        }
        if self.job.as_ref().is_some_and(|j| j.writes) {
            return;
        }
        self.ticket += 1;
        self.notice = None;
        self.job = Some(Job {
            id: self.ticket,
            label: t("report_servers.jobs.reading_usage"),
            reporter: Reporter::default(),
            writes: false,
        });
        cx.emit(ReportServersEvent::ReadUsage {
            connection,
            queries: [usage_query(&database), retention_query(&database)],
            ticket: self.ticket,
        });
        cx.notify();
    }

    /// The answer to [`ReportServersEvent::ReadUsage`].
    pub fn usage_read(
        &mut self,
        ticket: u64,
        answer: Result<[TextRows; 2], String>,
        cx: &mut Context<Self>,
    ) {
        let Some(job) = self.job.take_if(|j| j.id == ticket) else {
            return;
        };
        if job.reporter.cancel.is_cancelled() {
            self.fail(&SsrsError::Cancelled);
        } else {
            match answer {
                Ok([rows, retention]) => {
                    let log = UsageLog::from_rows(&rows, &retention);
                    self.usage = self.opened.as_ref().map(|opened| {
                        let idle = unused(&opened.inventory, &log);
                        (log, idle)
                    });
                    self.touch();
                }
                Err(problem) => {
                    self.notice = Some(Notice {
                        problem: true,
                        text: problem,
                    });
                }
            }
        }
        cx.notify();
    }

    pub(super) fn render_usage(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(opened) = &self.opened else {
            return self.render_nothing_open();
        };
        let ready = self.usage_choice(cx).is_some() && !self.busy();
        let form = page()
            .flex_none()
            .child(hint(t("report_servers.usage.intro")))
            .child(
                row()
                    .child(t("report_servers.usage.connection_label"))
                    .child(
                        div().w(s(260.0)).child(
                            Select::new(&self.usage_connection)
                                .small()
                                .disabled(self.connections.is_empty())
                                .placeholder(
                                    opened
                                        .place
                                        .profile()
                                        .and_then(|p| p.usage_connection.clone())
                                        .unwrap_or_else(|| {
                                            t("report_servers.usage.connection_placeholder")
                                        }),
                                ),
                        ),
                    )
                    .child(t("report_servers.usage.database_label"))
                    .child(
                        div()
                            .w(s(200.0))
                            .child(Input::new(&self.usage_database).small()),
                    )
                    .child(
                        Button::new("report-usage-read")
                            .small()
                            .primary()
                            .disabled(!ready)
                            .label(t("report_servers.usage.read_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.read_usage(cx))),
                    ),
            )
            .when(self.connections.is_empty(), |d| {
                d.child(hint(t("report_servers.usage.no_connections")))
            });
        let body = self.usage.as_ref().map(|(log, idle)| {
            let since = log
                .first_run
                .map(|at| {
                    at.with_timezone(&chrono::Local)
                        .format("%Y-%m-%d")
                        .to_string()
                })
                .unwrap_or_else(|| t("report_servers.usage.unknown_date"));
            let doubt = log.doubt(&opened.inventory);
            let mut line = if doubt.is_some() {
                tf("report_servers.usage.log_since", &[("date", since)])
            } else {
                tf(
                    "report_servers.usage.summary",
                    &[("date", since), ("count", count(idle.len()))],
                )
            };
            if let Some(days) = log.days_kept {
                line.push(' ');
                line.push_str(&tf(
                    "report_servers.usage.days_kept",
                    &[("days", count(days))],
                ));
            }
            (
                div()
                    .px(s(16.0))
                    .pb(s(8.0))
                    .child(hint(line))
                    .children(doubt.map(|why| {
                        div()
                            .text_color(Theme::warning())
                            .child(rows::sentence(&say(&why)))
                    })),
                self.grid(
                    &self.grids.usage,
                    || rows::usage(&opened.inventory, log, idle),
                    cx,
                ),
            )
        });
        let (summary, grid) = body.unzip();
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(form)
            .children(summary)
            .children(grid)
            .into_any_element()
    }
}
