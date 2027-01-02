//! One queue: its states, the jobs in one of them, and one job's inside.

use gpui::prelude::*;
use gpui::{AnyElement, Context, Div, div, px};
use gpui_component::button::Button;
use gpui_component::{Disableable as _, Selectable as _, Sizable as _};
use sqlly_core::{CellValue, MaskingOverrides};
use sqlly_services::audit_trail::AuditAction;
use sqlly_services::redis_queues::{
    self as rq, Detail, Job, Layout, Pace, Page, PageNote, Payload, State, payload::mask_trace,
};
use sqlly_services::tool_read::ToolTable;

use super::super::kit::{self, Load};
use super::{QueuesView, audit, column, heading, labels, note, port, queue_name, row, warning};
use crate::localization::{count, format, text};
use crate::theme::Theme;

impl QueuesView {
    pub(super) fn open_state(&mut self, state: State, offset: usize, cx: &mut Context<Self>) {
        self.change.reset();
        self.state = Some(state);
        self.offset = offset;
        self.load_page(cx);
    }

    /// Read the open page, again if it is on screen already.
    pub(super) fn load_page(&mut self, cx: &mut Context<Self>) {
        self.close_job();
        self.job_grid = None;
        let (Some(profile), Some(at), Some(state)) =
            (self.profile.clone(), self.queue.clone(), self.state)
        else {
            return;
        };
        let results = self
            .found
            .ready()
            .map(|found| found.results.clone())
            .unwrap_or_default();
        self.page = Load::Loading;
        let (ctx, offset) = (self.ctx.clone(), self.offset);
        self.page_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move { rq::jobs(&port, &at, state, offset, &results).await }
            },
            |this: &mut Self, result, cx| {
                match result {
                    Ok(page) => this.show_page(page, cx),
                    Err(error) => this.page = Load::Error(error),
                }
                cx.notify();
            },
        ));
        cx.notify();
    }

    fn show_page(&mut self, page: Page, cx: &mut Context<Self>) {
        let table = job_table(&page.jobs);
        self.job_grid = (!page.jobs.is_empty())
            .then(|| kit::grid(&table, cx))
            .flatten()
            .map(|grid| {
                let state = grid.read(cx).state.clone();
                let watch = cx.observe(&state, |this, _, cx| this.job_picked(cx));
                (grid, watch)
            });
        self.page = Load::Ready(page);
    }

    /// The jobs behind the grid's selection.
    pub(super) fn selected_jobs(&self, cx: &gpui::App) -> Vec<Job> {
        let (Some((grid, _)), Some(page)) = (&self.job_grid, self.page.ready()) else {
            return Vec::new();
        };
        crate::tool_dialog::selected_source_rows(grid, cx)
            .into_iter()
            .filter_map(|row| page.jobs.get(row).cloned())
            .collect()
    }

    fn job_picked(&mut self, cx: &mut Context<Self>) {
        // A question that named other jobs is no longer what was asked.
        self.change.withdraw();
        cx.notify();
        let Some(job) = self.selected_jobs(cx).into_iter().next() else {
            return;
        };
        if self.job.as_ref() == Some(&job) {
            return;
        }
        self.close_job();
        let (Some(profile), Some(at)) = (self.profile.clone(), self.queue.clone()) else {
            return;
        };
        self.job = Some(job.clone());
        self.detail = Load::Loading;
        let ctx = self.ctx.clone();
        self.detail_work = Some(kit::run_signed(
            &self.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let port = port(&ctx, &profile, cancel);
                async move { rq::detail(&port, &at, &job).await }
            },
            |this: &mut Self, result, cx| {
                this.detail = match result {
                    Ok(detail) => Load::Ready(detail),
                    Err(error) => Load::Error(error),
                };
                cx.notify();
            },
        ));
    }

    /// Show the job's values. Written to the audit trail first; when that
    /// fails they stay hidden.
    fn show_values(&mut self, cx: &mut Context<Self>) {
        let (Some(profile), Some(at), Some(job)) = (&self.profile, &self.queue, &self.job) else {
            return;
        };
        let subject = format!(
            "{} queue {} job {}",
            at.library.name(),
            at.title(),
            job.id_text()
        );
        match audit(AuditAction::Unmask, profile, subject, Some(1)) {
            Ok(()) => {
                // As the rules are now, not as they were when the tab opened.
                self.rules =
                    <crate::masking_rules::MaskingRules as crate::preferences::MaskingRulesFile>::load();
                self.reveal = true;
                self.reveal_error = None;
            }
            Err(error) => self.reveal_error = Some(error),
        }
        cx.notify();
    }

    pub(super) fn render_queue(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let at = self.queue.as_ref()?;
        let queue = self.open_queue()?;
        let body = div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(heading(format(
                "workbench.queues.queue_heading",
                &[
                    ("library", at.library.name().to_string()),
                    ("queue", queue_name(at)),
                ],
            )));
        if let Some(error) = &queue.error {
            return Some(
                body.child(warning(format(
                    "workbench.queues.queue_error",
                    &[("error", error)],
                )))
                .into_any_element(),
            );
        }
        if at.layout == Layout::Unknown {
            return Some(
                body.child(warning(text("workbench.queues.unknown_layout_detail")))
                    .into_any_element(),
            );
        }
        let states = queue.counts.iter().enumerate().map(|(i, (state, n))| {
            let state = *state;
            let name = labels::state(state);
            Button::new(("queues-state", i))
                .label(match n {
                    Some(n) => format!("{name} {}", count(*n)),
                    None => name,
                })
                .small()
                .selected(self.state == Some(state))
                .on_click(cx.listener(move |this, _, _, cx| this.open_state(state, 0, cx)))
        });
        let states = row().children(states.collect::<Vec<_>>());
        Some(
            body.child(pace_cards(&queue.pace))
                .child(states)
                .child(self.render_change(cx))
                .child(self.render_page(cx))
                .children(self.render_job(cx))
                .into_any_element(),
        )
    }

    fn render_page(&self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let page = match &self.page {
            Load::Idle => return div().into_any_element(),
            Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(page) => page,
        };
        let remark = page.note.map(|remark| match remark {
            PageNote::StalledLookedAt(n) => {
                format("workbench.queues.stalled_looked_at", &[("count", count(n))])
            }
            PageNote::FromScannedKeys => text("workbench.queues.from_scanned_keys"),
        });
        let offset = self.offset;
        let next = page.next;
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .children(remark.map(note))
            .child(match &self.job_grid {
                Some((grid, _)) => div()
                    .h(px(s(260.0)))
                    .flex_none()
                    .border_1()
                    .border_color(Theme::border())
                    .child(grid.clone())
                    .into_any_element(),
                None => note(text("workbench.queues.no_jobs")).into_any_element(),
            })
            .when(offset > 0 || next.is_some(), |d| {
                d.child(
                    row()
                        .child(
                            Button::new("queues-previous")
                                .label(text("workbench.queues.previous_page"))
                                .small()
                                .disabled(offset == 0)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some(state) = this.state {
                                        this.open_state(state, offset.saturating_sub(rq::PAGE), cx);
                                    }
                                })),
                        )
                        .child(
                            Button::new("queues-next")
                                .label(text("workbench.queues.next_page"))
                                .small()
                                .disabled(next.is_none())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let (Some(state), Some(next)) = (this.state, next) {
                                        this.open_state(state, next, cx);
                                    }
                                })),
                        )
                        .child(note(format(
                            "workbench.queues.page_from",
                            &[("first", count(offset + 1))],
                        ))),
                )
            })
            .into_any_element()
    }

    fn render_job(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let s = Theme::scaled;
        let job = self.job.as_ref()?;
        let body = div()
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .child(heading(format(
                "workbench.queues.job_heading",
                &[("id", job.id_text())],
            )));
        let detail = match &self.detail {
            Load::Idle => return None,
            Load::Loading => return Some(body.child(kit::loading()).into_any_element()),
            Load::Error(error) => {
                return Some(body.child(kit::error_block(error)).into_any_element());
            }
            Load::Ready(detail) => detail,
        };
        let shown = self.shown(detail);
        let part = |title: String, content: AnyElement| {
            div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .child(note(title))
                .child(content)
        };
        Some(
            body.child(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .gap_x(px(s(18.0)))
                    .gap_y(px(s(4.0)))
                    .children(detail.facts.iter().map(|(fact, value)| {
                        row()
                            .child(note(labels::fact(*fact)))
                            .child(labels::value(value))
                    })),
            )
            .when(shown.hides, |d| {
                d.child(
                    row()
                        .child(
                            Button::new("queues-reveal")
                                .label(text("workbench.queues.show_values"))
                                .small()
                                .on_click(cx.listener(|this, _, _, cx| this.show_values(cx))),
                        )
                        .child(note(text("workbench.queues.values_hidden"))),
                )
            })
            .children(
                self.reveal_error.as_ref().map(|error| {
                    warning(format("workbench.queues.audit_failed", &[("error", error)]))
                }),
            )
            .children(shown.error.map(|error| {
                part(
                    text("workbench.queues.part_error"),
                    div()
                        .text_color(Theme::error())
                        .child(error)
                        .into_any_element(),
                )
            }))
            .children(
                shown
                    .trace
                    .map(|trace| part(text("workbench.queues.part_trace"), code(&trace))),
            )
            .child(part(
                text("workbench.queues.part_payload"),
                match shown.payload {
                    Some(payload) => code(&payload),
                    None => note(labels::no_text(&detail.payload)).into_any_element(),
                },
            ))
            .when(detail.result != Payload::None, |d| {
                d.child(part(
                    text("workbench.queues.part_result"),
                    match shown.result {
                        Some(result) => code(&result),
                        None => note(labels::no_text(&detail.result)).into_any_element(),
                    },
                ))
            })
            .into_any_element(),
        )
    }

    fn shown(&self, detail: &Detail) -> Shown {
        let own = self
            .profile
            .as_ref()
            .map(|profile| profile.masking.clone())
            .unwrap_or_default();
        Shown::new(detail, self.reveal, &self.rules, &own)
    }
}

/// A job's texts as they may be painted.
struct Shown {
    payload: Option<String>,
    result: Option<String>,
    error: Option<String>,
    trace: Option<String>,
    /// Something is hidden that a click would show.
    hides: bool,
}

impl Shown {
    fn new(
        detail: &Detail,
        reveal: bool,
        rules: &crate::masking_rules::MaskingRules,
        own: &MaskingOverrides,
    ) -> Self {
        let plain = |source: &Option<String>| {
            source.as_ref().map(|source| {
                if reveal {
                    source.clone()
                } else {
                    mask_trace(source)
                }
            })
        };
        Self {
            payload: detail.payload.text(reveal, rules, own),
            result: detail.result.text(reveal, rules, own),
            error: plain(&detail.error),
            trace: plain(&detail.trace),
            hides: !reveal
                && (detail.payload.hides_values()
                    || detail.result.hides_values()
                    || detail.error.is_some()
                    || detail.trace.is_some()),
        }
    }
}

/// Text in the editor's font, one element per line.
fn code(source: &str) -> AnyElement {
    const LINES: usize = 400;
    let s = Theme::scaled;
    let total = source.lines().count();
    div()
        .p(px(s(8.0)))
        .rounded(px(s(4.0)))
        .border_1()
        .border_color(Theme::border())
        .bg(Theme::panel_bg())
        .font_family(Theme::editor_font_family())
        .text_size(px(Theme::font_size_ratio(0.9)))
        .children(source.lines().take(LINES).map(|line| {
            let line = line.replace('\t', "    ");
            div()
                .min_h(px(s(16.0)))
                .child(line.chars().take(2_000).collect::<String>())
        }))
        .when(total > LINES, |d| {
            d.child(note(format(
                "workbench.queues.lines_cut",
                &[("shown", count(LINES)), ("total", count(total))],
            )))
        })
        .into_any_element()
}

fn pace_cards(pace: &Pace) -> Div {
    let figure = |n: Option<i64>| n.map_or_else(|| "?".to_string(), count);
    let card = |label: String, n: Option<i64>, note: Option<String>| {
        kit::card(label, figure(n), note, None)
    };
    match pace {
        Pace::NotRecorded => note(text("workbench.queues.pace_not_recorded")),
        Pace::Kept {
            done_minute,
            done_hour,
            failed_hour,
        } => {
            let kept = || Some(text("workbench.queues.pace_kept_note"));
            kit::card_row()
                .child(card(
                    text("workbench.queues.pace_done_minute"),
                    *done_minute,
                    kept(),
                ))
                .child(card(
                    text("workbench.queues.pace_done_hour"),
                    *done_hour,
                    kept(),
                ))
                .child(card(
                    text("workbench.queues.pace_failed_hour"),
                    *failed_hour,
                    kept(),
                ))
        }
        Pace::Totals {
            done,
            failed,
            done_today,
            failed_today,
        } => kit::card_row()
            .child(card(text("workbench.queues.pace_done"), *done, None))
            .child(card(text("workbench.queues.pace_failed"), *failed, None))
            .when(done_today.is_some(), |d| {
                let utc = || Some(text("workbench.queues.pace_day_note"));
                d.child(card(
                    text("workbench.queues.pace_done_today"),
                    *done_today,
                    utc(),
                ))
                .child(card(
                    text("workbench.queues.pace_failed_today"),
                    *failed_today,
                    utc(),
                ))
            }),
    }
}

fn job_table(jobs: &[Job]) -> ToolTable {
    let time = |ms: Option<i64>| {
        ms.and_then(chrono::DateTime::from_timestamp_millis)
            .map_or(CellValue::Null, |at| {
                CellValue::String(at.format("%Y-%m-%d %H:%M:%S").to_string())
            })
    };
    ToolTable {
        columns: vec![
            column(text("workbench.queues.column_job"), "string"),
            column(text("workbench.queues.column_name"), "string"),
            column(labels::fact(rq::Fact::Created), "datetime"),
            column(labels::fact(rq::Fact::Due), "datetime"),
            column(labels::fact(rq::Fact::Finished), "datetime"),
            column(labels::fact(rq::Fact::Attempts), "integer"),
            column(labels::state(State::Stalled), "boolean"),
            column(text("workbench.queues.part_error"), "string"),
        ],
        rows: jobs
            .iter()
            .map(|job| {
                vec![
                    CellValue::String(job.id_text()),
                    job.name.clone().map_or(CellValue::Null, CellValue::String),
                    time(job.created),
                    time(job.due),
                    time(job.finished),
                    job.attempts.map_or(CellValue::Null, CellValue::I64),
                    CellValue::Bool(job.stalled),
                    // The message can quote the payload; its type cannot.
                    job.error
                        .as_deref()
                        .map(|e| mask_trace(e.lines().next().unwrap_or_default()))
                        .map_or(CellValue::Null, CellValue::String),
                ]
            })
            .collect(),
        truncated: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_of_a_job_is_painted_before_it_is_asked_for() {
        let detail = Detail {
            payload: Payload::Json(r#"{"to":"ann@x.org"}"#.into()),
            result: Payload::Text("ann".into()),
            error: Some("TypeError: ann".into()),
            trace: Some("TypeError: ann\n    at f (a.js:1:2)".into()),
            ..Detail::default()
        };
        let rules = Default::default();
        let own = MaskingOverrides::default();
        let hidden = Shown::new(&detail, false, &rules, &own);
        for part in [
            &hidden.payload,
            &hidden.result,
            &hidden.error,
            &hidden.trace,
        ] {
            assert!(!part.as_ref().unwrap().contains("ann"), "{part:?}");
        }
        assert!(hidden.hides);
        let shown = Shown::new(&detail, true, &rules, &own);
        assert!(shown.payload.unwrap().contains("ann@x.org") && !shown.hides);
    }

    #[test]
    fn the_job_list_shows_the_error_type_only() {
        let job = Job {
            id: b"1".to_vec(),
            error: Some("KeyError: ann".into()),
            ..Job::default()
        };
        let table = job_table(&[job]);
        assert_eq!(table.rows[0].len(), table.columns.len());
        assert_eq!(
            table.rows[0][7],
            CellValue::String("KeyError: [masked]".into())
        );
    }
}
