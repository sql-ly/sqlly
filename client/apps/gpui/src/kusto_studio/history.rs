//! Run history kept by the cluster: filter on the server, sort by cost, look
//! into one run, compare two, and see which applications, users and query
//! shapes use the most.
//!
//! The service shows other people's runs only to those with monitor or admin
//! permission and does not say when it left some out, so the page always says
//! whose runs it holds. Nothing read here is written to disk or sent to AI
//! unless the user opens or saves a query.

use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, SharedString, Window, div, px};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::{Input, InputEvent, InputState};
use sqlly_core::{CellValue, ResultColumn};
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::history::{
    self as model, Filter, GroupBy, Metric, Order, Outcome, RETENTION_DAYS, Run, Runs, Source,
    Totals, Window as TimeWindow,
};

use super::StudioContext;
use super::kit::{self, CancelOnDrop, Load};
use super::policies::read::{Guard, run_full};
use crate::line_diff::{DiffKind, diff_lines_capped};
use crate::localization;
use crate::number_format::{millis, short_bytes_f64};
use crate::segmented::segmented_control;
use crate::theme::Theme;

/// Lines of query text or comparison painted at once.
const SHOWN_LINES: usize = 400;
const SHOWN_LINE_CHARS: usize = 2_000;
const SHOWN_FIGURES: usize = 200;
const TIME_INPUT: &str = "%Y-%m-%d %H:%M";

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| HistoryView::new(ctx, window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Database,
    User,
    Application,
    WorkloadGroup,
    Text,
    MinDuration,
    MinCpu,
    MinMemory,
    From,
    To,
}

impl Field {
    const ALL: [Self; 10] = [
        Self::Database,
        Self::User,
        Self::Application,
        Self::WorkloadGroup,
        Self::Text,
        Self::MinDuration,
        Self::MinCpu,
        Self::MinMemory,
        Self::From,
        Self::To,
    ];

    fn label(self) -> String {
        localization::text(match self {
            Self::Database => "kusto_studio.history.database_field",
            Self::User => "kusto_studio.history.user_field",
            Self::Application => "kusto_studio.history.application_field",
            Self::WorkloadGroup => "kusto_studio.history.workload_group_field",
            Self::Text => "kusto_studio.history.text_field",
            Self::MinDuration => "kusto_studio.history.min_duration_field",
            Self::MinCpu => "kusto_studio.history.min_cpu_field",
            Self::MinMemory => "kusto_studio.history.min_memory_field",
            Self::From => "kusto_studio.history.from_field",
            Self::To => "kusto_studio.history.to_field",
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Range {
    Hours(u32),
    Custom,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Runs,
    Groups(GroupBy),
}

#[derive(Clone, Copy)]
enum Shown {
    One(usize),
    Two(usize, usize),
}

enum Listing {
    Runs(Runs),
    Groups(model::Groups),
}

/// A group whose runs are listed. It holds while its filter field still says
/// what was put there.
struct Only {
    field: Field,
    shown: String,
    by: GroupBy,
    key: String,
}

struct HistoryView {
    ctx: StudioContext,
    inputs: Vec<Entity<InputState>>,
    source: Source,
    range: Range,
    outcome: Outcome,
    order: Order,
    limit: usize,
    mode: Mode,
    only: Option<Only>,
    /// What is wrong with a typed filter, or what an action did.
    note: Option<(bool, String)>,
    totals: Load<Option<Totals>>,
    listing: Load<Listing>,
    grid: Option<Entity<SqllyDataTable>>,
    shown: Option<Shown>,
    totals_running: Option<CancelOnDrop>,
    listing_running: Option<Guard>,
}

impl HistoryView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let inputs = Field::ALL
            .into_iter()
            .map(|field| {
                let value = match field {
                    Field::Database => ctx.database(),
                    _ => String::new(),
                };
                let input = cx.new(|cx| InputState::new(window, cx));
                input.update(cx, |state, cx| state.set_value(value, window, cx));
                cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::PressEnter { .. }) {
                        this.search(cx);
                    }
                })
                .detach();
                input
            })
            .collect();
        let mut view = Self {
            ctx,
            inputs,
            source: Source::default(),
            range: Range::Hours(24),
            outcome: Outcome::default(),
            order: Order::default(),
            limit: 250,
            mode: Mode::Runs,
            only: None,
            note: None,
            totals: Load::Idle,
            listing: Load::Idle,
            grid: None,
            shown: None,
            totals_running: None,
            listing_running: None,
        };
        view.search(cx);
        view
    }

    fn value(&self, field: Field, cx: &App) -> String {
        self.inputs[field as usize]
            .read(cx)
            .value()
            .trim()
            .to_string()
    }

    /// The filter as typed, or what is wrong with it.
    fn filter(&self, cx: &App) -> Result<Filter, String> {
        let number = |field: Field| -> Result<Option<u64>, String> {
            let text = self.value(field, cx);
            if text.is_empty() {
                return Ok(None);
            }
            localization::parse_count(&text).map(Some).ok_or_else(|| {
                localization::format(
                    "kusto_studio.history.not_a_number",
                    &[("field", field.label())],
                )
            })
        };
        let time = |field: Field| {
            chrono::NaiveDateTime::parse_from_str(&self.value(field, cx), TIME_INPUT)
                .map(|time| time.and_utc())
                .map_err(|_| {
                    localization::format(
                        "kusto_studio.history.not_a_time",
                        &[("field", field.label())],
                    )
                })
        };
        let window = match self.range {
            Range::Hours(hours) => TimeWindow::LastHours(hours),
            Range::Custom => {
                let (from, to) = (time(Field::From)?, time(Field::To)?);
                if from >= to {
                    return Err(localization::text("kusto_studio.history.times_reversed"));
                }
                TimeWindow::Between(from, to)
            }
        };
        Ok(Filter {
            source: self.source,
            window,
            outcome: self.outcome,
            database: self.value(Field::Database, cx),
            user: self.value(Field::User, cx),
            application: self.value(Field::Application, cx),
            text: self.value(Field::Text, cx),
            workload_group: self.value(Field::WorkloadGroup, cx),
            only: self
                .only
                .as_ref()
                .filter(|only| self.value(only.field, cx) == only.shown)
                .map(|only| (only.by, only.key.clone())),
            min_duration_ms: number(Field::MinDuration)?,
            min_cpu_ms: number(Field::MinCpu)?,
            min_memory_mb: number(Field::MinMemory)?,
        })
    }

    fn search(&mut self, cx: &mut Context<Self>) {
        cx.notify();
        let filter = match self.filter(cx) {
            Ok(filter) => filter,
            Err(problem) => {
                self.note = Some((true, problem));
                return;
            }
        };
        self.note = filter.only.as_ref().map(|(_, key)| {
            let note = localization::format(
                "kusto_studio.history.exact_group_note",
                &[("group", single_line(key))],
            );
            (false, note)
        });
        self.shown = None;
        self.grid = None;
        self.totals = Load::Loading;
        self.listing = Load::Loading;
        let ctx = self.ctx.clone();
        self.totals_running = Some(kit::run_read(
            &ctx,
            filter.totals_command(),
            cx,
            |this, result, _| {
                this.totals_running = None;
                this.totals = match result {
                    Ok(table) => Load::Ready(model::read_totals(&table)),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        let (mode, limit) = (self.mode, self.limit);
        let command = match mode {
            Mode::Runs => filter.runs_command(self.order, limit),
            Mode::Groups(by) => filter.groups_command(by),
        };
        // Whole values: an ordinary read cuts a query's text at 8 KiB without
        // saying so, and that text is opened, saved and compared.
        self.listing_running = Some(run_full(&ctx, command, cx, move |this, result, cx| {
            this.listing_running = None;
            this.listing = match result {
                Ok(table) => {
                    let (listing, shown) = match mode {
                        Mode::Runs => {
                            let runs = model::read_runs(&table, limit);
                            let shown = runs_table(&runs.runs);
                            (Listing::Runs(runs), shown)
                        }
                        Mode::Groups(by) => {
                            let groups = model::read_groups(&table);
                            let shown = groups_table(by, &groups.groups);
                            (Listing::Groups(groups), shown)
                        }
                    };
                    this.grid = kit::grid(&shown, cx);
                    Load::Ready(listing)
                }
                Err(error) => Load::Error(error),
            };
        }));
    }

    fn runs(&self) -> &[Run] {
        match self.listing.ready() {
            Some(Listing::Runs(runs)) => &runs.runs,
            _ => &[],
        }
    }

    fn selected(&self, cx: &App) -> Vec<usize> {
        self.grid
            .as_ref()
            .map(|grid| crate::tool_dialog::selected_source_rows(grid, cx))
            .unwrap_or_default()
    }

    fn ask_for_selection(&mut self, message: String) {
        self.note = Some((true, message));
    }

    fn show_details(&mut self, cx: &mut Context<Self>) {
        self.note = None;
        match self.selected(cx).first() {
            Some(row) => self.shown = Some(Shown::One(*row)),
            None => self.ask_for_selection(select_one_run()),
        }
        cx.notify();
    }

    fn compare_selected(&mut self, cx: &mut Context<Self>) {
        self.note = None;
        match self.selected(cx)[..] {
            [first, second] => self.shown = Some(Shown::Two(first, second)),
            _ => self.ask_for_selection(localization::text("kusto_studio.history.select_two_runs")),
        }
        cx.notify();
    }

    fn open_run(&mut self, cx: &mut Context<Self>) {
        self.note = None;
        let row = self.selected(cx).first().copied();
        match row.and_then(|row| self.runs().get(row)).cloned() {
            Some(run) => {
                if run.text_may_be_cut() {
                    self.note = Some((true, text_cut_note()));
                }
                self.open_text(run.text, run.database, cx);
            }
            None => self.ask_for_selection(select_one_run()),
        }
        cx.notify();
    }

    /// Open a query that ran, marked with its database when the tab will be
    /// on another one.
    fn open_text(&self, text: String, database: Option<String>, cx: &mut Context<Self>) {
        let text = match database {
            Some(database) if !database.eq_ignore_ascii_case(&self.ctx.database()) => {
                let line = localization::format(
                    "kusto_studio.history.ran_in_database_comment",
                    &[("database", single_line(&database))],
                );
                format!("// {line}\n{text}")
            }
            _ => text,
        };
        self.ctx.open_kql(
            localization::text("kusto_studio.history.opened_tab_title"),
            text,
            cx,
        );
    }

    fn save_run(&mut self, cx: &mut Context<Self>) {
        self.note = None;
        let row = self.selected(cx).first().copied();
        let Some(run) = row.and_then(|row| self.runs().get(row)).cloned() else {
            self.ask_for_selection(select_one_run());
            cx.notify();
            return;
        };
        if run.text_may_be_cut() {
            self.note = Some((true, text_cut_note()));
            cx.notify();
            return;
        }
        let name: String = single_line(&run.text).chars().take(40).collect();
        let draft = super::saved_queries::files::Draft {
            name,
            folder: String::new(),
            query: sqlly_kusto::saved_queries::SavedQuery {
                connection: Some(self.ctx.profile.name.clone()),
                database: run.database,
                description: None,
                tags: Vec::new(),
                text: run.text,
            },
        };
        let save = cx.background_spawn(async move {
            super::saved_queries::files::save(
                &super::saved_queries::files::library_root(),
                draft,
                None,
            )
        });
        cx.spawn(async move |this, cx| {
            let result = save.await;
            let _ = this.update(cx, |this, cx| {
                this.note = Some(match result {
                    Ok(path) => {
                        super::saved_queries::tell_library(cx);
                        (
                            false,
                            localization::format(
                                "kusto_studio.history.saved_note",
                                &[("path", path.display().to_string())],
                            ),
                        )
                    }
                    Err(error) => (
                        true,
                        localization::format(
                            "kusto_studio.history.save_failed",
                            &[("error", error)],
                        ),
                    ),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// From a group to its runs, or to the heaviest query of a shape.
    fn open_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.note = None;
        let row = self.selected(cx).first().copied();
        let group = match self.listing.ready() {
            Some(Listing::Groups(groups)) => row.and_then(|row| groups.groups.get(row)).cloned(),
            _ => None,
        };
        let Some(group) = group else {
            self.ask_for_selection(localization::text("kusto_studio.history.select_one_group"));
            cx.notify();
            return;
        };
        if let Some((text, database)) = group.sample {
            if model::text_may_be_cut(&text) {
                self.note = Some((true, text_cut_note()));
            }
            self.open_text(text, database, cx);
            cx.notify();
            return;
        }
        let target = match self.mode {
            Mode::Groups(by @ GroupBy::User) => Some((Field::User, by)),
            Mode::Groups(by @ GroupBy::WorkloadGroup) => Some((Field::WorkloadGroup, by)),
            Mode::Groups(by @ GroupBy::Application) => Some((Field::Application, by)),
            Mode::Groups(GroupBy::Shape) | Mode::Runs => None,
        };
        let Some((field, by)) = target.filter(|_| !group.key.is_empty()) else {
            self.ask_for_selection(localization::text("kusto_studio.history.group_has_no_name"));
            cx.notify();
            return;
        };
        let key = group.key;
        self.inputs[field as usize].update(cx, |state, cx| {
            state.set_value(key.clone(), window, cx);
        });
        self.only = Some(Only {
            field,
            shown: self.value(field, cx),
            by,
            key,
        });
        self.mode = Mode::Runs;
        self.search(cx);
    }

    // ---- rendering ---------------------------------------------------------

    fn field(&self, field: Field, width: f32) -> AnyElement {
        let s = Theme::scaled;
        div()
            .w(px(s(width)))
            .flex()
            .flex_col()
            .gap(px(s(2.0)))
            .child(dim(field.label()))
            .child(Input::new(&self.inputs[field as usize]).small())
            .into_any_element()
    }

    /// A switch that searches again when changed.
    fn switch<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        items: Vec<(T, String)>,
        selected: T,
        set: impl Fn(&mut Self, T) + 'static,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let this = cx.entity().downgrade();
        segmented_control(id, items, selected, move |value, _, cx| {
            let _ = this.update(cx, |this, cx| {
                set(this, value);
                this.search(cx);
            });
        })
        .into_any_element()
    }

    fn filters(&self, cx: &mut Context<Self>) -> AnyElement {
        let text = localization::text;
        let days = |days: u32| {
            localization::format(
                "kusto_studio.history.last_days_option",
                &[("days", localization::count(days))],
            )
        };
        let range = self.switch(
            "kusto-history-range",
            vec![
                (
                    Range::Hours(1),
                    text("kusto_studio.history.last_hour_option"),
                ),
                (
                    Range::Hours(24),
                    text("kusto_studio.history.last_24_hours_option"),
                ),
                (Range::Hours(7 * 24), days(7)),
                (Range::Hours(RETENTION_DAYS * 24), days(RETENTION_DAYS)),
                (Range::Custom, text("kusto_studio.history.custom_option")),
            ],
            self.range,
            |this, range| this.range = range,
            cx,
        );
        let source = self.switch(
            "kusto-history-source",
            vec![
                (Source::Queries, text("kusto_studio.history.queries_option")),
                (
                    Source::CommandsAndQueries,
                    text("kusto_studio.history.commands_and_queries_option"),
                ),
            ],
            self.source,
            |this, source| this.source = source,
            cx,
        );
        let outcome = self.switch(
            "kusto-history-outcome",
            vec![
                (Outcome::Any, text("kusto_studio.history.any_state_option")),
                (
                    Outcome::Completed,
                    text("kusto_studio.history.completed_option"),
                ),
                (
                    Outcome::NotCompleted,
                    text("kusto_studio.history.not_completed_option"),
                ),
            ],
            self.outcome,
            |this, outcome| this.outcome = outcome,
            cx,
        );
        let mode = self.switch(
            "kusto-history-mode",
            vec![
                (Mode::Runs, text("kusto_studio.history.runs_option")),
                (
                    Mode::Groups(GroupBy::Shape),
                    text("kusto_studio.history.by_shape_option"),
                ),
                (
                    Mode::Groups(GroupBy::Application),
                    text("kusto_studio.history.by_application_option"),
                ),
                (
                    Mode::Groups(GroupBy::User),
                    text("kusto_studio.history.by_user_option"),
                ),
                (
                    Mode::Groups(GroupBy::WorkloadGroup),
                    text("kusto_studio.history.by_workload_group_option"),
                ),
            ],
            self.mode,
            |this, mode| this.mode = mode,
            cx,
        );
        let ordering = (self.mode == Mode::Runs).then(|| {
            row()
                .child(self.switch(
                    "kusto-history-order",
                    vec![
                        (Order::Cpu, text("kusto_studio.history.by_cpu_option")),
                        (
                            Order::Duration,
                            text("kusto_studio.history.by_duration_option"),
                        ),
                        (Order::Memory, text("kusto_studio.history.by_memory_option")),
                        (Order::Newest, text("kusto_studio.history.newest_option")),
                    ],
                    self.order,
                    |this, order| this.order = order,
                    cx,
                ))
                .child(
                    self.switch(
                        "kusto-history-limit",
                        [100usize, 250, 1_000]
                            .into_iter()
                            .map(|limit| {
                                let label = localization::format(
                                    "kusto_studio.history.top_option",
                                    &[("count", localization::count(limit))],
                                );
                                (limit, label)
                            })
                            .collect(),
                        self.limit,
                        |this, limit| this.limit = limit,
                        cx,
                    ),
                )
        });
        let custom = (self.range == Range::Custom).then(|| {
            row()
                .child(self.field(Field::From, 170.0))
                .child(self.field(Field::To, 170.0))
        });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(row().child(range).child(source).child(outcome))
            .children(custom)
            .child(
                row()
                    .child(self.field(Field::Database, 160.0))
                    .child(self.field(Field::User, 160.0))
                    .child(self.field(Field::Application, 160.0))
                    .child(self.field(Field::WorkloadGroup, 130.0))
                    .child(self.field(Field::Text, 240.0))
                    .child(self.field(Field::MinDuration, 110.0))
                    .child(self.field(Field::MinCpu, 110.0))
                    .child(self.field(Field::MinMemory, 110.0))
                    .child(
                        Button::new("kusto-history-search")
                            .small()
                            .primary()
                            .disabled(self.listing.is_loading())
                            .label(text("kusto_studio.history.search_button"))
                            .on_click(cx.listener(|this, _, _, cx| this.search(cx))),
                    ),
            )
            .child(row().child(mode).children(ordering))
            .into_any_element()
    }

    /// Whose runs these are. Always shown: the service does not say when it
    /// held some back.
    fn scope(&self) -> AnyElement {
        let totals = match &self.totals {
            Load::Ready(Some(totals)) => totals,
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(None) => {
                return dim(scope_unknown());
            }
            _ => return kit::loading(),
        };
        let scope = match totals.users {
            Some(0) => localization::text("kusto_studio.history.scope_none"),
            Some(1) => localization::text("kusto_studio.history.scope_one_user"),
            Some(users) => localization::format(
                "kusto_studio.history.scope_many_users",
                &[("users", localization::count(users))],
            ),
            None => scope_unknown(),
        };
        let mut cards = kit::card_row().child(kit::card(
            localization::text("kusto_studio.history.matching_runs_card"),
            localization::count(totals.runs),
            totals
                .oldest
                .zip(totals.newest)
                .map(|(oldest, newest)| format!("{} – {}", when(oldest), when(newest))),
            None,
        ));
        if let Some(failed) = totals.not_completed {
            cards = cards.child(kit::card(
                localization::text("kusto_studio.history.not_completed_card"),
                localization::count(failed),
                None,
                (failed > 0).then(Theme::warning),
            ));
        }
        if let Some(cpu) = totals.cpu_ms {
            cards = cards.child(kit::card(
                localization::text("kusto_studio.history.total_cpu_card"),
                millis(cpu),
                None,
                None,
            ));
        }
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(cards)
            .child(dim(scope))
            .into_any_element()
    }

    fn listing(&self, cx: &mut Context<Self>) -> AnyElement {
        let listing = match &self.listing {
            Load::Ready(listing) => listing,
            Load::Error(error) => return kit::error_block(error),
            _ => return kit::loading(),
        };
        let (count, more) = match listing {
            Listing::Runs(runs) => (runs.runs.len(), runs.more),
            Listing::Groups(groups) => (groups.groups.len(), groups.more),
        };
        if count == 0 {
            return dim(localization::text("kusto_studio.history.nothing_matched"));
        }
        let button = |id: &'static str, label: String| Button::new(id).small().label(label);
        let text = localization::text;
        let actions = match listing {
            Listing::Runs(_) => row()
                .child(
                    button(
                        "kusto-history-details",
                        text("kusto_studio.history.details_button"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.show_details(cx))),
                )
                .child(
                    button(
                        "kusto-history-open",
                        text("kusto_studio.history.open_button"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.open_run(cx))),
                )
                .child(
                    button(
                        "kusto-history-compare",
                        text("kusto_studio.history.compare_button"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.compare_selected(cx))),
                )
                .child(
                    button(
                        "kusto-history-save",
                        text("kusto_studio.history.save_button"),
                    )
                    .on_click(cx.listener(|this, _, _, cx| this.save_run(cx))),
                ),
            Listing::Groups(_) => row().child(
                button(
                    "kusto-history-group",
                    if self.mode == Mode::Groups(GroupBy::Shape) {
                        text("kusto_studio.history.open_heaviest_button")
                    } else {
                        text("kusto_studio.history.show_group_runs_button")
                    },
                )
                .on_click(cx.listener(|this, _, window, cx| this.open_group(window, cx))),
            ),
        };
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .children(more.then(|| {
                dim(localization::format(
                    "kusto_studio.history.first_only_note",
                    &[("count", localization::count(count))],
                ))
            }))
            .child(actions)
            .children(
                self.grid
                    .clone()
                    .map(|grid| div().h(px(Theme::scaled(340.0))).child(grid)),
            )
            .into_any_element()
    }

    fn details(&self) -> Option<AnyElement> {
        let runs = self.runs();
        match self.shown? {
            Shown::One(row) => Some(run_details(runs.get(row)?)),
            Shown::Two(first, second) => Some(comparison(runs.get(first)?, runs.get(second)?)),
        }
    }
}

impl Render for HistoryView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let note = self.note.as_ref().map(|(problem, text)| {
            div()
                .text_color(if *problem {
                    Theme::warning()
                } else {
                    Theme::text_dim()
                })
                .child(text.clone())
        });
        kit::page(
            "kusto-history",
            localization::text("kusto_studio.history.title"),
            localization::format(
                "kusto_studio.history.summary",
                &[("days", localization::count(RETENTION_DAYS))],
            ),
        )
        .child(self.filters(cx))
        .child(self.scope())
        .children(note)
        .child(self.listing(cx))
        .children(self.details())
    }
}

pub(super) fn row() -> gpui::Div {
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_end()
        .gap(px(Theme::scaled(8.0)))
}

pub(super) fn dim(text: String) -> AnyElement {
    div()
        .text_color(Theme::text_dim())
        .child(text)
        .into_any_element()
}

pub(super) fn heading(text: String) -> gpui::Div {
    div().font_weight(gpui::FontWeight::SEMIBOLD).child(text)
}

fn when(time: chrono::DateTime<chrono::Utc>) -> String {
    time.format("%Y-%m-%d %H:%M:%S UTC").to_string()
}

pub(super) fn single_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub(super) fn column(name: String, data_type: &str) -> ResultColumn {
    ResultColumn {
        name,
        data_type: data_type.to_string(),
        nullable: true,
    }
}

pub(super) fn text_cell(text: Option<String>) -> CellValue {
    text.map(CellValue::String).unwrap_or(CellValue::Null)
}

/// One decimal, so a column of milliseconds sorts and reads as numbers.
fn number_cell(value: Option<f64>) -> CellValue {
    value
        .map(|v| CellValue::F64((v * 10.0).round() / 10.0))
        .unwrap_or(CellValue::Null)
}

/// Counted in thousands like every other size in the app, and like the filter.
fn megabytes(bytes: Option<i64>) -> CellValue {
    number_cell(bytes.map(|b| b as f64 / 1_000_000.0))
}

fn time_cell(time: Option<chrono::DateTime<chrono::Utc>>) -> CellValue {
    text_cell(time.map(when))
}

fn runs_table(runs: &[Run]) -> RawTable {
    let text = localization::text;
    RawTable {
        columns: vec![
            column(text("kusto_studio.history.started_column"), "string"),
            column(text("kusto_studio.history.duration_column"), "real"),
            column(text("kusto_studio.history.cpu_column"), "real"),
            column(text("kusto_studio.history.memory_column"), "real"),
            column(text("kusto_studio.history.state_column"), "string"),
            column(text("kusto_studio.history.user_column"), "string"),
            column(text("kusto_studio.history.application_column"), "string"),
            column(text("kusto_studio.history.database_column"), "string"),
            column(text("kusto_studio.history.query_column"), "string"),
        ],
        rows: runs
            .iter()
            .map(|run| {
                vec![
                    time_cell(run.started),
                    number_cell(run.duration_ms),
                    number_cell(run.cpu_ms),
                    megabytes(run.memory_bytes),
                    text_cell(run.state.clone()),
                    text_cell(run.user.clone().or_else(|| run.principal.clone())),
                    text_cell(run.application.clone()),
                    text_cell(run.database.clone()),
                    CellValue::String(preview(&run.text)),
                ]
            })
            .collect(),
        truncated: false,
    }
}

fn preview(text: &str) -> String {
    let head: String = text.chars().take(1_000).collect();
    single_line(&head).chars().take(300).collect()
}

fn groups_table(by: GroupBy, groups: &[model::LoadGroup]) -> RawTable {
    let text = localization::text;
    let key = match by {
        GroupBy::Application => "kusto_studio.history.group_application_column",
        GroupBy::User => "kusto_studio.history.group_user_column",
        GroupBy::WorkloadGroup => "kusto_studio.history.group_workload_column",
        GroupBy::Shape => "kusto_studio.history.group_shape_column",
    };
    let count = |n: Option<i64>| n.map(CellValue::I64).unwrap_or(CellValue::Null);
    RawTable {
        columns: vec![
            column(text(key), "string"),
            column(text("kusto_studio.history.group_runs_column"), "long"),
            column(text("kusto_studio.history.group_failed_column"), "long"),
            column(text("kusto_studio.history.group_users_column"), "long"),
            column(text("kusto_studio.history.group_cpu_column"), "real"),
            column(text("kusto_studio.history.group_average_column"), "real"),
            column(text("kusto_studio.history.group_p95_column"), "real"),
            column(text("kusto_studio.history.group_memory_column"), "real"),
            column(text("kusto_studio.history.group_last_column"), "string"),
        ],
        rows: groups
            .iter()
            .map(|group| {
                vec![
                    CellValue::String(if group.key.is_empty() {
                        text("kusto_studio.history.not_reported")
                    } else {
                        preview(&group.key)
                    }),
                    CellValue::I64(group.runs),
                    count(group.not_completed),
                    count(group.users),
                    number_cell(group.cpu_ms),
                    number_cell(group.average_ms),
                    number_cell(group.p95_ms),
                    megabytes(group.peak_memory_bytes),
                    time_cell(group.last_run),
                ]
            })
            .collect(),
        truncated: false,
    }
}

fn metric_label(metric: Metric) -> String {
    localization::text(match metric {
        Metric::Duration => "kusto_studio.history.metric_duration",
        Metric::Cpu => "kusto_studio.history.metric_cpu",
        Metric::Memory => "kusto_studio.history.metric_memory",
        Metric::ScannedExtents => "kusto_studio.history.metric_scanned_extents",
        Metric::TotalExtents => "kusto_studio.history.metric_total_extents",
        Metric::ScannedRows => "kusto_studio.history.metric_scanned_rows",
        Metric::TotalRows => "kusto_studio.history.metric_total_rows",
        Metric::CacheHitShare => "kusto_studio.history.metric_cache_hits",
    })
}

fn metric_value(metric: Metric, value: Option<f64>) -> String {
    let Some(value) = value else {
        return figure_not_reported();
    };
    match metric {
        Metric::Duration | Metric::Cpu => millis(value),
        Metric::Memory => short_bytes_f64(value),
        Metric::CacheHitShare => format!("{}%", localization::decimal(value * 100.0, 1)),
        _ => localization::decimal(value, 0),
    }
}

/// `label: value` lines. The value is the service's own text.
fn facts(rows: Vec<(String, String)>) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .flex()
        .flex_col()
        .gap(px(s(2.0)))
        .children(rows.into_iter().map(|(label, value)| {
            div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .child(
                    div()
                        .w(px(s(210.0)))
                        .flex_none()
                        .text_color(Theme::text_dim())
                        .child(label),
                )
                .child(div().flex_1().min_w_0().child(value))
        }))
}

/// Query text, line by line: the shaper takes one line at a time.
fn code<'a>(lines: impl Iterator<Item = (Option<DiffKind>, &'a str)>) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .p(px(s(8.0)))
        .rounded(px(s(6.0)))
        .border_1()
        .border_color(Theme::border())
        .font_family(Theme::editor_font_family())
        .children(lines.map(|(kind, line)| {
            let (mark, color) = match kind {
                Some(DiffKind::Added) => ("+ ", Some(Theme::success())),
                Some(DiffKind::Removed) => ("- ", Some(Theme::error())),
                Some(DiffKind::Same) => ("  ", None),
                None => ("", None),
            };
            let mut text = String::from(mark);
            text.extend(line.chars().take(SHOWN_LINE_CHARS));
            div()
                .min_h(px(s(16.0)))
                .when_some(color, |d, color| d.text_color(color))
                .child(SharedString::from(text))
        }))
}

fn run_details(run: &Run) -> AnyElement {
    let s = Theme::scaled;
    let mut cards = kit::card_row();
    for metric in Metric::ALL {
        if let Some(value) = run.figure(metric) {
            cards = cards.child(kit::card(
                metric_label(metric),
                metric_value(metric, Some(value)),
                None,
                None,
            ));
        }
    }
    let label = localization::text;
    let mut rows = vec![(
        label("kusto_studio.history.detail_started"),
        run.started.map(when).unwrap_or_else(figure_not_reported),
    )];
    for (name, value) in [
        (label("kusto_studio.history.detail_state"), &run.state),
        (label("kusto_studio.history.detail_failure"), &run.failure),
        (label("kusto_studio.history.detail_kind"), &run.kind),
        (label("kusto_studio.history.detail_user"), &run.user),
        (
            label("kusto_studio.history.detail_principal"),
            &run.principal,
        ),
        (
            label("kusto_studio.history.detail_application"),
            &run.application,
        ),
        (label("kusto_studio.history.detail_database"), &run.database),
        (
            label("kusto_studio.history.detail_workload_group"),
            &run.workload_group,
        ),
        (label("kusto_studio.history.detail_request_id"), &run.id),
        (
            label("kusto_studio.history.detail_client_request_id"),
            &run.client_id,
        ),
    ] {
        if let Some(value) = value {
            rows.push((name, single_line(value)));
        }
    }
    let statistics = [
        (
            label("kusto_studio.history.cache_statistics_heading"),
            &run.cache,
        ),
        (
            label("kusto_studio.history.scan_statistics_heading"),
            &run.scanned,
        ),
        (
            label("kusto_studio.history.result_statistics_heading"),
            &run.results,
        ),
        (
            label("kusto_studio.history.request_properties_heading"),
            &run.properties,
        ),
    ]
    .into_iter()
    .filter_map(|(title, value)| {
        let (figures, cut) = model::figures(value.as_ref()?, SHOWN_FIGURES);
        if figures.is_empty() {
            return None;
        }
        let figures = figures
            .into_iter()
            .map(|(name, value)| (name, single_line(&value)))
            .collect();
        Some(
            div()
                .flex()
                .flex_col()
                .gap(px(s(4.0)))
                .child(heading(title))
                .child(facts(figures))
                .children(
                    cut.then(|| dim(localization::text("kusto_studio.history.figures_cut_note"))),
                ),
        )
    })
    .collect::<Vec<_>>();
    let long = run.text.lines().count() > SHOWN_LINES
        || run
            .text
            .lines()
            .any(|line| line.chars().count() > SHOWN_LINE_CHARS);
    div()
        .flex()
        .flex_col()
        .gap(px(s(10.0)))
        .child(heading(localization::text(
            "kusto_studio.history.details_heading",
        )))
        .child(cards)
        .child(facts(rows))
        .children(statistics)
        .child(heading(localization::text(
            "kusto_studio.history.query_text_heading",
        )))
        .children(
            run.text_may_be_cut()
                .then(|| div().text_color(Theme::warning()).child(text_cut_note())),
        )
        .child(code(
            run.text.lines().take(SHOWN_LINES).map(|line| (None, line)),
        ))
        .children(long.then(|| dim(localization::text("kusto_studio.history.text_long_note"))))
        .into_any_element()
}

fn comparison(first: &Run, second: &Run) -> AnyElement {
    let s = Theme::scaled;
    let cell = |text: String, width: f32| div().w(px(s(width))).flex_none().child(text);
    let title = |run: &Run| run.started.map(when).unwrap_or_else(figure_not_reported);
    let figures = model::compare(first, second).into_iter().map(|change| {
        let ratio = change.ratio().map(|ratio| {
            localization::format(
                "kusto_studio.history.times_as_much",
                &[("ratio", localization::decimal(ratio, 2))],
            )
        });
        div()
            .flex()
            .flex_row()
            .gap(px(s(8.0)))
            .child(cell(metric_label(change.metric), 210.0).text_color(Theme::text_dim()))
            .child(cell(metric_value(change.metric, change.first), 190.0))
            .child(cell(metric_value(change.metric, change.second), 190.0))
            .child(cell(ratio.unwrap_or_default(), 160.0))
    });
    let same_shape = model::shape(&first.text) == model::shape(&second.text);
    let diff = diff_lines_capped(&first.text, &second.text, 5_000);
    let cut = diff.truncated || diff.lines.len() > SHOWN_LINES;
    div()
        .flex()
        .flex_col()
        .gap(px(s(10.0)))
        .child(heading(localization::text(
            "kusto_studio.history.comparison_heading",
        )))
        .child(
            div()
                .flex()
                .flex_row()
                .gap(px(s(8.0)))
                .child(cell(String::new(), 210.0))
                .child(cell(title(first), 190.0))
                .child(cell(title(second), 190.0)),
        )
        .children(figures)
        .child(dim(localization::text(if first.text == second.text {
            "kusto_studio.history.same_text_note"
        } else if same_shape {
            "kusto_studio.history.same_shape_note"
        } else {
            "kusto_studio.history.different_shape_note"
        })))
        .child(code(
            diff.lines
                .iter()
                .take(SHOWN_LINES)
                .map(|line| (Some(line.kind), line.text.as_str())),
        ))
        .children(cut.then(|| {
            dim(localization::text(
                "kusto_studio.history.comparison_cut_note",
            ))
        }))
        .into_any_element()
}

fn figure_not_reported() -> String {
    localization::text("kusto_studio.history.figure_not_reported")
}

fn text_cut_note() -> String {
    localization::text("kusto_studio.history.text_cut_note")
}

fn scope_unknown() -> String {
    localization::text("kusto_studio.history.scope_unknown")
}

fn select_one_run() -> String {
    localization::text("kusto_studio.history.select_one_run")
}
