//! How the jobs surface looks.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, Render, SharedString, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, Textarea};
use gpui_component::select::Select;
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use serde_json::Value;

use super::super::kit::{self, Load};
use super::{
    Jobs, KINDS, Panel, Pending, WORK, array, is_bad, key_of, local_time, outcome, target, words,
    work_text,
};
use crate::localization::{format, text};
use crate::theme::Theme;

impl Jobs {
    fn render_list(&self, list: &Value, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let mut out = div().flex().flex_col().gap(px(s(4.0)));
        for (index, job) in array(list, "jobs").iter().enumerate() {
            let Some(key) = key_of(job) else {
                continue;
            };
            let last = job["last"]["outcome"].as_str();
            let status = if job["running"] == true {
                text("workbench.jobs.running")
            } else if job["paused"] == true {
                text("workbench.jobs.paused")
            } else {
                last.map_or_else(|| text("workbench.jobs.never_run"), outcome)
            };
            let bad = job["paused"] == true || last.is_some_and(is_bad);
            let label = SharedString::from(key.1.clone());
            let chosen = self.panel == Panel::Job && self.selected.as_ref() == Some(&key);
            out = out.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new(("jobs-job", index))
                            .small()
                            .ghost()
                            .selected(chosen)
                            .label(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.select(key.clone(), cx);
                            })),
                    )
                    .child(
                        div()
                            .text_color(if bad {
                                Theme::error()
                            } else {
                                Theme::text_dim()
                            })
                            .child(status),
                    ),
            );
        }
        for problem in array(list, "problems") {
            out = out.child(div().text_color(Theme::error()).child(format(
                "workbench.jobs.file_problem",
                &[
                    ("file", problem["file"].as_str().unwrap_or_default()),
                    ("error", problem["error"].as_str().unwrap_or_default()),
                ],
            )));
        }
        out
    }

    fn render_job(&self, job: &Value, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let scheduled = !job["scheduled"].is_null();
        let has_times = !job["schedule"].is_null();
        let last = job["last"]["outcome"].as_str();
        let next = match local_time(&job["scheduled"]["next"]) {
            Some(next) => next,
            None if has_times => text("workbench.jobs.not_scheduled"),
            None => text("workbench.jobs.by_hand"),
        };
        let channels: Vec<&str> = array(job, "deliver")
            .iter()
            .filter_map(Value::as_str)
            .collect();
        let needs_consent = !job["needs_consent"].is_null();
        let busy = self.busy;
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .children(
                job["description"]
                    .as_str()
                    .map(|d| div().child(d.to_string())),
            )
            .child(
                kit::card_row()
                    .child(kit::card(
                        text("workbench.jobs.next_run"),
                        next,
                        job["schedule"]["cron"].as_str().map(str::to_string),
                        None,
                    ))
                    .child(kit::card(
                        text("workbench.jobs.last_result"),
                        last.map_or_else(|| text("workbench.jobs.never_run"), outcome),
                        local_time(&job["last"]["started"]),
                        last.is_some_and(is_bad).then(Theme::error),
                    ))
                    .child(kit::card(
                        text("workbench.jobs.sends_to"),
                        if channels.is_empty() {
                            text("workbench.jobs.nobody")
                        } else {
                            channels.join(", ")
                        },
                        None,
                        None,
                    )),
            )
            .child(code(std::format!("{}\n{}", target(job), work_text(job))))
            .when(job["paused"] == true, |d| {
                d.child(warning(text("workbench.jobs.paused_help")))
            })
            .when(job["scheduled"]["differs_from_file"] == true, |d| {
                d.child(warning(text("workbench.jobs.schedule_changed")))
            })
            .when(needs_consent, |d| {
                d.child(warning(text("workbench.jobs.needs_consent")))
            })
            .child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("jobs-run")
                            .small()
                            .primary()
                            .label(text("workbench.jobs.run_now"))
                            .disabled(busy || needs_consent)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.act_or_ask("run", cx);
                            })),
                    )
                    .when(needs_consent, |d| {
                        d.child(
                            Button::new("jobs-allow")
                                .small()
                                .outline()
                                .label(text("workbench.jobs.allow"))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| this.ask_allow(cx))),
                        )
                    })
                    .when(has_times, |d| {
                        d.child(
                            Button::new("jobs-schedule")
                                .small()
                                .outline()
                                .label(if scheduled {
                                    text("workbench.jobs.schedule_again")
                                } else {
                                    text("workbench.jobs.schedule")
                                })
                                .disabled(busy || needs_consent)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.act_or_ask("schedule", cx);
                                })),
                        )
                    })
                    .when(scheduled, |d| {
                        d.child(
                            Button::new("jobs-unschedule")
                                .small()
                                .outline()
                                .label(text("workbench.jobs.unschedule"))
                                .disabled(busy)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    let args = this.job_args("unschedule");
                                    this.act(args, None, cx);
                                })),
                        )
                    })
                    .child(
                        Button::new("jobs-remove")
                            .small()
                            .outline()
                            .label(text("workbench.jobs.remove"))
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.ask_remove(cx))),
                    ),
            )
            .child(heading(text("workbench.jobs.history")))
            .child(self.render_history())
    }

    fn render_history(&self) -> AnyElement {
        match (&self.history, &self.history_grid) {
            (Load::Loading, _) => kit::loading(),
            (Load::Error(e), _) => kit::error_block(e),
            (Load::Ready(_), Some(grid)) => div()
                .h(px(Theme::scaled(280.0)))
                .child(grid.clone())
                .into_any_element(),
            (Load::Ready(_) | Load::Idle, _) => {
                dim(text("workbench.jobs.never_run")).into_any_element()
            }
        }
    }

    fn render_form(&self, list: Option<&Value>, cx: &mut Context<Self>) -> Div {
        let work = self
            .work
            .read(cx)
            .selected_index(cx)
            .and_then(|ix| WORK.get(ix.row).copied())
            .unwrap_or("read");
        let mut channels: Vec<String> = list
            .map(|list| array(list, "channels"))
            .unwrap_or_default()
            .iter()
            .filter_map(|channel| channel["name"].as_str().map(str::to_string))
            .collect();
        channels.dedup();
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(10.0)))
            .max_w(px(Theme::scaled(640.0)))
            .child(heading(text("workbench.jobs.add_job")))
            .child(field(
                text("workbench.jobs.field_name"),
                Input::new(&self.name),
            ))
            .map(|form| {
                if self.command.is_empty() {
                    self.render_work(form, work)
                } else {
                    form.child(field(
                        text("workbench.jobs.field_command"),
                        code(std::format!("sqlly-cli {}", self.command.join(" "))),
                    ))
                }
            })
            .child(field(
                text("workbench.jobs.field_cron"),
                Input::new(&self.cron),
            ))
            .children((!channels.is_empty()).then(|| {
                let boxes = channels.into_iter().enumerate().map(|(index, name)| {
                    let chosen = self.send_to.contains(&name);
                    Checkbox::new(("jobs-send-to", index))
                        .checked(chosen)
                        .label(name.clone())
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            this.send_to.retain(|other| *other != name);
                            if *checked {
                                this.send_to.push(name.clone());
                            }
                            cx.notify();
                        }))
                });
                field(
                    text("workbench.jobs.sends_to"),
                    div().flex().flex_col().children(boxes),
                )
            }))
            .child(
                div().flex().child(
                    Button::new("jobs-save")
                        .small()
                        .primary()
                        .label(text("workbench.jobs.save"))
                        .disabled(self.busy)
                        .on_click(cx.listener(|this, _, _, cx| this.save_job(cx))),
                ),
            )
    }

    /// The part of the form that says what the job does.
    fn render_work(&self, form: Div, work: &str) -> Div {
        let source_label = if work == "script" {
            text("workbench.jobs.field_script")
        } else {
            text("workbench.jobs.field_sql")
        };
        let writes_file = matches!(work, "csv" | "excel" | "parquet" | "dump");
        let reads = !matches!(work, "script" | "dump");
        form.child(field(
            text("workbench.jobs.field_connection"),
            Select::new(&self.connection).w_full(),
        ))
        .child(field(
            text("workbench.jobs.field_database"),
            Input::new(&self.database),
        ))
        .child(field(
            text("workbench.jobs.field_work"),
            Select::new(&self.work).w_full(),
        ))
        .when(work != "dump", |d| {
            d.child(field(source_label, Textarea::new(&self.source)))
        })
        .when(writes_file, |d| {
            d.child(field(
                text("workbench.jobs.field_output"),
                Input::new(&self.output),
            ))
        })
        .when(reads, |d| {
            d.child(field(
                text("workbench.jobs.field_when"),
                Input::new(&self.when),
            ))
            .child(dim(text("workbench.jobs.when_help")))
        })
    }

    fn render_channels(&self, list: Option<&Value>, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        let row = self.kind.read(cx).selected_index(cx).map(|ix| ix.row);
        let kind = row
            .and_then(|row| KINDS.get(row).copied())
            .unwrap_or("slack");
        let help = match kind {
            "teams" => text("workbench.jobs.secret_teams"),
            "webhook" => text("workbench.jobs.secret_webhook"),
            "email" => text("workbench.jobs.secret_email"),
            _ => text("workbench.jobs.secret_slack"),
        };
        let busy = self.busy;
        let mut rows = div().flex().flex_col().gap(px(s(6.0)));
        let channels = list.map(|list| array(list, "channels")).unwrap_or_default();
        if channels.is_empty() {
            rows = rows.child(dim(text("workbench.jobs.no_channels")));
        }
        for (index, channel) in channels.iter().enumerate() {
            let Some((file, name)) = key_of(channel) else {
                continue;
            };
            let args = move |action: &str| {
                let file = std::format!("--file={file}");
                words(&["channel", action, &name, &file])
            };
            let (test, remove) = (args("test"), args("remove"));
            rows = rows.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(8.0)))
                    .child(channel["name"].as_str().unwrap_or_default().to_string())
                    .child(dim(channel["kind"]
                        .as_str()
                        .unwrap_or_default()
                        .to_string()))
                    .child(
                        Button::new(("jobs-channel-test", index))
                            .small()
                            .outline()
                            .label(text("workbench.jobs.send_test"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.act(test.clone(), None, cx);
                            })),
                    )
                    .child(
                        Button::new(("jobs-channel-remove", index))
                            .small()
                            .outline()
                            .label(text("workbench.jobs.remove"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.act(remove.clone(), None, cx);
                            })),
                    ),
            );
        }
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .max_w(px(s(640.0)))
            .child(heading(text("workbench.jobs.channels")))
            .child(rows)
            .child(heading(text("workbench.jobs.add_channel")))
            .child(field(
                text("workbench.jobs.field_kind"),
                Select::new(&self.kind).w_full(),
            ))
            .child(field(
                text("workbench.jobs.field_name"),
                Input::new(&self.channel_name),
            ))
            .when(kind == "email", |d| {
                d.child(field(
                    text("workbench.jobs.field_recipients"),
                    Input::new(&self.recipients),
                ))
            })
            .child(field(
                text("workbench.jobs.field_secret"),
                Input::new(&self.secret),
            ))
            .child(dim(help))
            .child(
                div().flex().child(
                    Button::new("jobs-channel-save")
                        .small()
                        .primary()
                        .label(text("workbench.jobs.save"))
                        .disabled(busy)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.save_channel(window, cx);
                        })),
                ),
            )
    }

    fn render_pending(&self, pending: &Pending, cx: &mut Context<Self>) -> Div {
        let s = Theme::scaled;
        div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .p(px(s(10.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::error())
            .child(pending.question.clone())
            .children(pending.work.clone().map(code))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .gap(px(s(8.0)))
                    .child(
                        Button::new("jobs-confirm")
                            .small()
                            .danger()
                            .label(text("workbench.jobs.go_ahead"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                if let Some(pending) = this.pending.take() {
                                    this.act(pending.args, None, cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("jobs-cancel")
                            .small()
                            .outline()
                            .label(text("workbench.jobs.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.pending = None;
                                cx.notify();
                            })),
                    ),
            )
    }

    fn panel_button(
        &self,
        id: &'static str,
        label: String,
        panel: Panel,
        cx: &mut Context<Self>,
    ) -> Button {
        Button::new(id)
            .small()
            .outline()
            .label(label)
            .selected(self.panel == panel)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.panel = if this.panel == panel {
                    Panel::Job
                } else {
                    panel
                };
                this.command = Vec::new();
                this.pending = None;
                this.notice = None;
                cx.notify();
            }))
    }
}

impl Render for Jobs {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let s = Theme::scaled;
        let list = self.list.ready();
        let empty = list.is_some_and(|list| {
            array(list, "jobs").is_empty() && array(list, "problems").is_empty()
        });
        let toolbar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .gap(px(s(8.0)))
            .child(self.panel_button(
                "jobs-add",
                text("workbench.jobs.add_job"),
                Panel::AddJob,
                cx,
            ))
            .child(self.panel_button(
                "jobs-channels",
                text("workbench.jobs.channels"),
                Panel::Channels,
                cx,
            ))
            .child(
                Button::new("jobs-refresh")
                    .small()
                    .outline()
                    .label(text("workbench.jobs.refresh"))
                    .disabled(self.list.is_loading() || self.busy)
                    .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
            );
        let body = match self.panel {
            Panel::AddJob => Some(self.render_form(list, cx)),
            Panel::Channels => Some(self.render_channels(list, cx)),
            Panel::Job => self.job().map(|job| self.render_job(job, cx)),
        };
        kit::page(
            "workbench-jobs",
            text("workbench.jobs.tab_title"),
            text("workbench.jobs.summary"),
        )
        .child(toolbar)
        .children(match &self.list {
            Load::Loading | Load::Idle => Some(kit::loading()),
            Load::Error(e) => Some(kit::error_block(e)),
            Load::Ready(_) if empty => Some(dim(text("workbench.jobs.empty")).into_any_element()),
            Load::Ready(list) => Some(self.render_list(list, cx).into_any_element()),
        })
        .when(self.busy, |d| d.child(dim(text("workbench.jobs.working"))))
        .children(self.notice.as_ref().map(|notice| {
            div()
                .text_color(if notice.failed {
                    Theme::error()
                } else {
                    Theme::text()
                })
                .child(notice.text.clone())
        }))
        .children(self.pending.as_ref().map(|p| self.render_pending(p, cx)))
        .children(body)
    }
}

fn heading(label: String) -> Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(label)
}

fn dim(label: String) -> Div {
    div().text_color(Theme::text_dim()).child(label)
}

fn warning(label: String) -> Div {
    div().text_color(Theme::warning()).child(label)
}

fn code(value: String) -> Div {
    div()
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .child(value)
}

fn field(label: String, control: impl IntoElement) -> Div {
    div()
        .flex()
        .flex_col()
        .gap(px(Theme::scaled(3.0)))
        .child(dim(label))
        .child(control)
}
