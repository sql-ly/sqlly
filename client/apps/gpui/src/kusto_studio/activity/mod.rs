//! Running queries: what the cluster is doing now, who asked for it, what it
//! costs, and a way to stop it. The two lists read themselves again every
//! few seconds while they are on screen.

pub(super) mod shared;

use std::hash::{Hash as _, Hasher as _};
use std::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use std::time::Instant;

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Window, div, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, Sizable as _};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::activity::{
    self as model, CancelAnswer, Poller, SHOW_OWN_RUNNING_QUERIES, SHOW_RUNNING_COMMANDS,
    SHOW_RUNNING_QUERIES, Work, WorkKind,
};
use sqlly_kusto::operations::Since;
// std's Instant panics in the browser build.
#[cfg(target_arch = "wasm32")]
use web_time::Instant;

use self::shared::{
    ReadPane, choices, clock, dim, heading, notice, row, selected_row, settle, utc,
};
use super::StudioContext;
use super::kit::{self, CancelOnDrop};
use crate::extent_xray::model::FetchError;
use crate::localization;
use crate::theme::Theme;

const DEFAULT_INTERVAL: u64 = 10;
const INTERVALS: [u64; 4] = [5, 10, 30, 60];
/// Characters of a query shown where it is named in a sentence.
const NAMED_CHARS: usize = 300;

pub fn build(ctx: StudioContext, _: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ActivityView::new(ctx, cx)).into()
}

/// One of the two live lists.
struct Lane {
    kind: WorkKind,
    poller: Poller,
    running: Option<CancelOnDrop>,
    /// `None` until the first answer.
    work: Option<Vec<Work>>,
    truncated: bool,
    error: Option<FetchError>,
    /// The service or the account's rights allow only its own queries.
    own_only: bool,
    /// Asking again would only be refused again.
    refused: bool,
    grid: Option<Entity<SqllyDataTable>>,
    keys: Vec<u64>,
}

impl Lane {
    fn new(kind: WorkKind) -> Self {
        Self {
            kind,
            poller: Poller::new(DEFAULT_INTERVAL),
            running: None,
            work: None,
            truncated: false,
            error: None,
            own_only: false,
            refused: false,
            grid: None,
            keys: Vec::new(),
        }
    }

    fn command(&self) -> &'static str {
        match self.kind {
            WorkKind::Command => SHOW_RUNNING_COMMANDS,
            WorkKind::Query if self.own_only => SHOW_OWN_RUNNING_QUERIES,
            WorkKind::Query => SHOW_RUNNING_QUERIES,
        }
    }

    fn selected<'a>(&'a self, cx: &App) -> Option<&'a Work> {
        let row = selected_row(self.grid.as_ref()?, cx)?;
        self.work.as_ref()?.get(row)
    }
}

enum CancelState {
    Sending,
    Answered(CancelAnswer),
    Refused(FetchError),
}

struct Cancelled {
    work: Work,
    state: CancelState,
    /// Whether the list read after the answer still has it.
    still_listed: Option<bool>,
    _sending: Option<CancelOnDrop>,
}

struct ActivityView {
    ctx: StudioContext,
    opened: Instant,
    drawn: bool,
    lanes: [Lane; 2],
    /// The query or command the user is asked about. A copy, so a refresh
    /// that moves the rows cannot change which one is meant.
    asking: Option<Work>,
    cancelled: Option<Cancelled>,
    since: Since,
    heavy: Entity<ReadPane>,
}

fn lane_index(kind: WorkKind) -> usize {
    match kind {
        WorkKind::Query => 0,
        WorkKind::Command => 1,
    }
}

impl ActivityView {
    fn new(ctx: StudioContext, cx: &mut Context<Self>) -> Self {
        let since = Since::Day;
        let heavy = cx.new(|cx| {
            ReadPane::new(
                ctx.clone(),
                "kusto-heavy-commands",
                localization::text("kusto_studio.activity.heavy_title"),
                localization::text("kusto_studio.activity.heavy_empty"),
                model::heavy_commands(since.kql()),
                cx,
            )
            .arranged(|table| model::arrange_commands(&table))
            .with_note(localization::format(
                "kusto_studio.activity.heavy_note",
                &[("count", localization::count(model::HEAVY_COMMAND_ROWS))],
            ))
        });
        let mut this = Self {
            ctx,
            opened: Instant::now(),
            drawn: false,
            lanes: [Lane::new(WorkKind::Query), Lane::new(WorkKind::Command)],
            asking: None,
            cancelled: None,
            since,
            heavy,
        };
        this.read(WorkKind::Query, cx);
        this.read(WorkKind::Command, cx);
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        this
    }

    fn now(&self) -> u64 {
        self.opened.elapsed().as_secs()
    }

    /// Once a second. A panel that was not drawn since the last tick is
    /// behind another section, tab or window: it reads nothing.
    fn tick(&mut self, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.drawn) {
            return;
        }
        let now = self.now();
        for kind in [WorkKind::Query, WorkKind::Command] {
            let lane = &mut self.lanes[lane_index(kind)];
            lane.poller.drawn();
            if lane.poller.tick(now) && !lane.refused {
                self.read(kind, cx);
            }
        }
        cx.notify();
    }

    fn read(&mut self, kind: WorkKind, cx: &mut Context<Self>) {
        let ctx = self.ctx.clone();
        let lane = &mut self.lanes[lane_index(kind)];
        if !lane.poller.started() {
            return;
        }
        let command = lane.command();
        let guard = kit::run_read(&ctx, command, cx, move |this, result, cx| {
            this.answer(kind, result, cx);
        });
        self.lanes[lane_index(kind)].running = Some(guard);
        cx.notify();
    }

    /// Read again now, dropping an answer that was asked for earlier.
    fn read_afresh(&mut self, kind: WorkKind, cx: &mut Context<Self>) {
        let now = self.now();
        let lane = &mut self.lanes[lane_index(kind)];
        lane.running = None;
        lane.refused = false;
        lane.poller.ended(now);
        self.read(kind, cx);
    }

    fn answer(
        &mut self,
        kind: WorkKind,
        result: Result<RawTable, FetchError>,
        cx: &mut Context<Self>,
    ) {
        let now = self.now();
        let result = result.map_err(|error| settle(&self.ctx, error));
        let lane = &mut self.lanes[lane_index(kind)];
        lane.running = None;
        lane.poller.ended(now);
        match result {
            Ok(table) => {
                let work = model::parse_running(&table, kind);
                lane.truncated = table.truncated;
                lane.error = None;
                show(lane, &work, cx);
                lane.work = Some(work);
                self.check_cancelled(kind);
            }
            Err(FetchError::Denied(_) | FetchError::Unsupported(_))
                if kind == WorkKind::Query && !lane.own_only =>
            {
                lane.own_only = true;
                self.read(kind, cx);
            }
            Err(error) => {
                // An old list must not pass for what runs now.
                lane.work = None;
                lane.grid = None;
                lane.keys.clear();
                lane.refused = !matches!(error, FetchError::Failed(_));
                lane.error = Some(error);
            }
        }
    }

    /// After a cancel was answered, say whether the work is still there.
    fn check_cancelled(&mut self, kind: WorkKind) {
        let lane = &self.lanes[lane_index(kind)];
        let Some(cancelled) = self
            .cancelled
            .as_mut()
            .filter(|c| c.work.kind == kind && matches!(c.state, CancelState::Answered(_)))
        else {
            return;
        };
        let listed = lane
            .work
            .iter()
            .flatten()
            .any(|work| work.id == cancelled.work.id);
        // A list that was cut short cannot say that something is gone.
        cancelled.still_listed = (listed || !lane.truncated).then_some(listed);
    }

    fn cancel(&mut self, work: Work, cx: &mut Context<Self>) {
        self.asking = None;
        let Some(command) = work.cancel_command() else {
            return;
        };
        let kind = work.kind;
        let ctx = self.ctx.clone();
        let sending = kit::run_change(&ctx, command, cx, move |this, result, cx| {
            let result = result.map_err(|error| settle(&this.ctx, error));
            let Some(cancelled) = &mut this.cancelled else {
                return;
            };
            cancelled._sending = None;
            cancelled.state = match result {
                Ok(table) => CancelState::Answered(model::cancel_answer(&table)),
                Err(error) => CancelState::Refused(error),
            };
            this.read_afresh(kind, cx);
        });
        self.cancelled = Some(Cancelled {
            work,
            state: CancelState::Sending,
            still_listed: None,
            _sending: Some(sending),
        });
        cx.notify();
    }

    fn set_interval(&mut self, seconds: u64, cx: &mut Context<Self>) {
        for lane in &mut self.lanes {
            lane.poller.interval = seconds;
        }
        cx.notify();
    }

    fn set_since(&mut self, since: Since, cx: &mut Context<Self>) {
        self.since = since;
        self.heavy.update(cx, |pane, cx| {
            pane.set_command(model::heavy_commands(since.kql()), cx)
        });
        cx.notify();
    }

    fn toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let poller = &self.lanes[0].poller;
        let paused = poller.paused;
        let intervals = INTERVALS.map(|seconds| {
            let label = localization::format(
                "kusto_studio.activity.interval_option",
                &[("seconds", localization::count(seconds))],
            );
            (seconds, label)
        });
        let age = poller.age(self.now()).map(|age| {
            dim(localization::format(
                "kusto_studio.activity.updated_line",
                &[("seconds", localization::count(age))],
            ))
        });
        row()
            .child(dim(localization::text(
                "kusto_studio.activity.interval_label",
            )))
            .child(choices(
                "kusto-activity-interval",
                intervals,
                poller.interval,
                cx,
                Self::set_interval,
            ))
            .child(
                Button::new("kusto-activity-pause")
                    .small()
                    .outline()
                    .label(if paused {
                        localization::text("kusto_studio.activity.resume_button")
                    } else {
                        localization::text("kusto_studio.activity.pause_button")
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        for lane in &mut this.lanes {
                            lane.poller.paused = !lane.poller.paused;
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("kusto-activity-refresh")
                    .small()
                    .outline()
                    .disabled(self.lanes.iter().all(|lane| lane.poller.in_flight()))
                    .label(localization::text("kusto_studio.activity.refresh_button"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        for kind in [WorkKind::Query, WorkKind::Command] {
                            this.lanes[lane_index(kind)].refused = false;
                            this.read(kind, cx);
                        }
                    })),
            )
            .children(age)
            .into_any_element()
    }

    fn lane(&self, kind: WorkKind, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let lane = &self.lanes[lane_index(kind)];
        let (title, nothing, button_id) = match kind {
            WorkKind::Query => (
                localization::text("kusto_studio.activity.queries_title"),
                localization::text("kusto_studio.activity.queries_empty"),
                "kusto-cancel-query",
            ),
            WorkKind::Command => (
                localization::text("kusto_studio.activity.commands_title"),
                localization::text("kusto_studio.activity.commands_empty"),
                "kusto-cancel-command",
            ),
        };
        let scope = match kind {
            WorkKind::Query if lane.own_only => {
                localization::text("kusto_studio.activity.queries_own_note")
            }
            WorkKind::Query => localization::text("kusto_studio.activity.queries_scope_note"),
            WorkKind::Command => localization::text("kusto_studio.activity.commands_scope_note"),
        };
        let selected = lane.selected(cx).cloned();
        let body = match (&lane.error, &lane.work, &lane.grid) {
            (Some(error), _, _) => kit::error_block(error),
            (None, Some(work), _) if work.is_empty() => dim(nothing).into_any_element(),
            (None, Some(_), Some(grid)) => {
                div().h(px(s(240.0))).child(grid.clone()).into_any_element()
            }
            _ => kit::loading(),
        };
        let has_rows = lane.work.as_ref().is_some_and(|work| !work.is_empty());
        let count = lane.work.as_ref().map(|work| {
            let count = localization::count(work.len());
            dim(if lane.truncated {
                localization::format("kusto_studio.activity.at_least_count", &[("count", count)])
            } else {
                localization::format("kusto_studio.activity.running_count", &[("count", count)])
            })
        });
        let action = has_rows.then(|| {
            // A second cancel would replace the first one before it is sent.
            let sending = self
                .cancelled
                .as_ref()
                .is_some_and(|c| matches!(c.state, CancelState::Sending));
            let has_id = selected
                .as_ref()
                .is_some_and(|work| work.cancel_command().is_some());
            let can = has_id && !sending;
            let hint = match &selected {
                None => localization::text("kusto_studio.activity.select_hint"),
                Some(_) if !has_id => localization::text("kusto_studio.activity.no_id_hint"),
                Some(work) => named(work),
            };
            row()
                .child(
                    Button::new(button_id)
                        .small()
                        .disabled(!can)
                        .label(match kind {
                            WorkKind::Query => {
                                localization::text("kusto_studio.activity.cancel_query_button")
                            }
                            WorkKind::Command => {
                                localization::text("kusto_studio.activity.cancel_command_button")
                            }
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.asking = this.lanes[lane_index(kind)].selected(cx).cloned();
                            cx.notify();
                        })),
                )
                .child(dim(hint).flex_1().min_w_0().truncate())
        });
        div()
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(row().child(heading(title)).children(count))
            .child(dim(scope))
            .child(body)
            .children(action)
            .into_any_element()
    }

    fn question(&self, work: &Work, cx: &mut Context<Self>) -> AnyElement {
        let user = work
            .user
            .clone()
            .unwrap_or_else(|| localization::text("kusto_studio.activity.user_not_reported"));
        let (question, detail) = match work.kind {
            WorkKind::Query => (
                localization::format("kusto_studio.activity.confirm_query", &[("user", &user)]),
                localization::text("kusto_studio.activity.confirm_query_detail"),
            ),
            WorkKind::Command => (
                localization::format("kusto_studio.activity.confirm_command", &[("user", &user)]),
                localization::text("kusto_studio.activity.confirm_command_detail"),
            ),
        };
        let target = work.clone();
        notice(Theme::warning())
            .child(heading(question))
            .child(
                div()
                    .font_family(Theme::editor_font_family())
                    .child(named(work)),
            )
            .child(dim(detail))
            .child(
                row()
                    .child(
                        Button::new("kusto-cancel-confirm")
                            .small()
                            .danger()
                            .label(localization::text("kusto_studio.activity.confirm_button"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.cancel(target.clone(), cx);
                            })),
                    )
                    .child(
                        Button::new("kusto-cancel-keep")
                            .small()
                            .outline()
                            .label(localization::text("kusto_studio.activity.keep_button"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.asking = None;
                                cx.notify();
                            })),
                    ),
            )
            .into_any_element()
    }

    fn outcome(&self, cancelled: &Cancelled, cx: &mut Context<Self>) -> AnyElement {
        let (edge, said) = match &cancelled.state {
            CancelState::Sending => (
                Theme::border(),
                dim(localization::text("kusto_studio.activity.cancel_sending")).into_any_element(),
            ),
            CancelState::Refused(error) => (Theme::error(), kit::error_block(error)),
            CancelState::Answered(answer) => {
                let edge = match answer.succeeded {
                    Some(false) => Theme::warning(),
                    _ => Theme::border(),
                };
                let said = if answer.text.is_empty() {
                    localization::text("kusto_studio.activity.cancel_answer_empty")
                } else {
                    localization::format(
                        "kusto_studio.activity.cancel_answer",
                        &[("answer", &answer.text)],
                    )
                };
                (edge, div().child(said).into_any_element())
            }
        };
        let after = cancelled.still_listed.map(|listed| {
            div().child(if listed {
                localization::text("kusto_studio.activity.cancel_still_listed")
            } else {
                localization::text("kusto_studio.activity.cancel_gone")
            })
        });
        notice(edge)
            .child(heading(localization::text(
                "kusto_studio.activity.cancel_result_title",
            )))
            .child(
                div()
                    .font_family(Theme::editor_font_family())
                    .child(named(&cancelled.work)),
            )
            .child(said)
            .children(after)
            .child(
                row().child(
                    Button::new("kusto-cancel-dismiss")
                        .xsmall()
                        .outline()
                        .disabled(matches!(cancelled.state, CancelState::Sending))
                        .label(localization::text("kusto_studio.activity.dismiss_button"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.cancelled = None;
                            cx.notify();
                        })),
                ),
            )
            .into_any_element()
    }
}

/// The start of a query's text on one line, cut with an ellipsis.
fn named(work: &Work) -> String {
    let mut words = work.text.split_whitespace().collect::<Vec<_>>().join(" ");
    if let Some((cut, _)) = words.char_indices().nth(NAMED_CHARS) {
        words.truncate(cut);
        words.push('…');
    }
    words
}

/// Put `work` in the lane's grid without losing the reader's place.
fn show(lane: &mut Lane, work: &[Work], cx: &mut Context<ActivityView>) {
    let keys: Vec<u64> = work.iter().enumerate().map(|(i, w)| key(w, i)).collect();
    let (columns, rows) = grid_rows(lane.kind, work);
    // A grid made without rows has columns only as wide as their names.
    if lane.keys.is_empty() && !keys.is_empty() {
        lane.grid = None;
    }
    let fresh = lane.grid.is_none();
    crate::activity_monitor::apply_live_rows(&mut lane.grid, &lane.keys, columns, rows, &keys, cx);
    lane.keys = keys;
    if fresh && let Some(grid) = &lane.grid {
        let state = grid.read(cx).state.clone();
        cx.observe(&state, |_, _, cx| cx.notify()).detach();
    }
}

/// What keeps the selection on the same query when the rows move.
fn key(work: &Work, row: usize) -> u64 {
    let mut hasher = std::hash::DefaultHasher::new();
    match &work.id {
        Some(id) => id.hash(&mut hasher),
        None => (row, &work.text).hash(&mut hasher),
    }
    hasher.finish()
}

fn grid_rows(kind: WorkKind, work: &[Work]) -> (Vec<ResultColumn>, Vec<Vec<CellValue>>) {
    let missing = localization::text("kusto_studio.activity.not_reported");
    let mut titles = vec![
        localization::text("kusto_studio.activity.user_column"),
        localization::text("kusto_studio.activity.duration_column"),
        localization::text("kusto_studio.activity.database_column"),
        localization::text("kusto_studio.activity.state_column"),
        localization::text("kusto_studio.activity.started_column"),
    ];
    match kind {
        WorkKind::Query => {
            titles.extend([
                localization::text("kusto_studio.activity.application_column"),
                localization::text("kusto_studio.activity.cpu_column"),
                localization::text("kusto_studio.activity.memory_column"),
                localization::text("kusto_studio.activity.workload_group_column"),
                localization::text("kusto_studio.activity.query_column"),
            ]);
        }
        WorkKind::Command => {
            titles.push(localization::text("kusto_studio.activity.command_column"))
        }
    }
    let columns = titles
        .into_iter()
        .map(|name| ResultColumn {
            name,
            data_type: "string".into(),
            nullable: false,
        })
        .collect();
    let rows = work
        .iter()
        .map(|w| {
            let seconds = |value: Option<f64>| value.map(clock);
            let mut cells = vec![
                w.user.clone(),
                seconds(w.duration_seconds),
                w.database.clone(),
                w.state.clone(),
                w.started.map(utc),
            ];
            if kind == WorkKind::Query {
                cells.extend([
                    w.application.clone(),
                    seconds(w.cpu_seconds),
                    w.memory_peak_bytes
                        .map(|n| crate::number_format::short_bytes(n.max(0) as u64)),
                    w.workload_group.clone(),
                ]);
            }
            cells.push(Some(w.text.clone()));
            cells
                .into_iter()
                .map(|cell| {
                    let text = cell.unwrap_or_else(|| missing.clone());
                    // The grid's text shaper panics on a line break.
                    CellValue::String(text.split_whitespace().collect::<Vec<_>>().join(" "))
                })
                .collect()
        })
        .collect();
    (columns, rows)
}

impl Render for ActivityView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.drawn = true;
        let ranges = [
            (
                Since::Hour,
                localization::text("kusto_studio.activity.range_hour"),
            ),
            (
                Since::Day,
                localization::text("kusto_studio.activity.range_day"),
            ),
            (
                Since::Week,
                localization::text("kusto_studio.activity.range_week"),
            ),
        ];
        let question = self.asking.as_ref().map(|work| self.question(work, cx));
        let outcome = self.cancelled.as_ref().map(|c| self.outcome(c, cx));
        kit::page(
            "kusto-activity",
            localization::text("kusto_studio.activity.title"),
            localization::text("kusto_studio.activity.summary"),
        )
        .child(self.toolbar(cx))
        .children(question)
        .children(outcome)
        .child(self.lane(WorkKind::Query, cx))
        .child(self.lane(WorkKind::Command, cx))
        .child(choices(
            "kusto-heavy-range",
            ranges,
            self.since,
            cx,
            Self::set_since,
        ))
        .child(self.heavy.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn work(text: &str) -> Work {
        model::parse_running(
            &RawTable::from_text(
                &["ClientActivityId", "Text", "Duration"],
                &[&["id-1", text, "00:01:00"]],
            ),
            WorkKind::Query,
        )
        .remove(0)
    }

    #[test]
    fn live_cells_hold_no_line_break_and_say_what_is_missing() {
        let work = [work("T\r\n| take 10\n\n")];
        for kind in [WorkKind::Query, WorkKind::Command] {
            let (columns, rows) = grid_rows(kind, &work);
            assert_eq!(columns.len(), rows[0].len());
            let missing = localization::text("kusto_studio.activity.not_reported");
            assert_eq!(rows[0][0], CellValue::String(missing));
            assert_eq!(rows[0][1], CellValue::String("0:01:00".into()));
            assert_eq!(
                rows[0].last(),
                Some(&CellValue::String("T | take 10".into()))
            );
        }
    }

    #[test]
    fn a_long_query_is_cut_where_it_is_named() {
        let name = named(&work(&"é ".repeat(1_000)));
        assert_eq!(name.chars().count(), NAMED_CHARS + 1);
        assert!(name.ends_with('…'));
    }

    #[test]
    fn a_query_keeps_its_key_when_its_row_moves() {
        let mut work = work("T");
        assert_eq!(key(&work, 0), key(&work, 5));
        work.id = None;
        assert_ne!(key(&work, 0), key(&work, 5));
    }
}
