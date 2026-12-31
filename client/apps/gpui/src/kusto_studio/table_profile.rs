//! The Table Profile section: how large a table is, what its columns hold,
//! and how large it may become.
//!
//! Values are read from a sample unless the user asks for every row, and
//! the page says which. The size forecast is an estimate with its inputs
//! next to it.

use std::collections::{BTreeMap, VecDeque};

use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{AnyElement, AnyView, App, Context, Entity, Render, Subscription, Window, div, px};
use gpui_component::Sizable as _;
use gpui_component::button::Button;
use gpui_component::select::{SearchableVec, Select, SelectEvent, SelectState};
use sqlly_core::CellValue;
use sqlly_datatable::SqllyDataTable;
use sqlly_kusto::RawTable;
use sqlly_kusto::schema_script::Column;
use sqlly_kusto::table_profile::{self, ColumnProfile, Sample, SizeInput, TableDetails, Volume};

use super::StudioContext;
use super::kit::{self, CancelOnDrop, CommandPane, Load};
use super::schema::{note, text_table, warning};
use crate::extent_xray::model::FetchError;
use crate::localization;
use crate::number_format::short_bytes_f64;
use crate::schema_tree::kusto::{KustoStudioPage, PendingStudioTarget, take_studio_target};
use crate::segmented::segmented_control;
use crate::theme::Theme;
use crate::tool_dialog::{MASKED_CELL, SavedMasks, saved_masks, table_column_is_masked};

const FORECAST_DAYS: [u32; 4] = [30, 90, 180, 365];

pub fn build(ctx: StudioContext, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| TableProfileView::new(ctx, window, cx)).into()
}

/// How much `.show table … data statistics` reads.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Scope {
    /// 1% of the hot cache.
    Quick,
    /// 10% of the hot cache.
    Hot,
    /// 1% of all data, cold included.
    All,
}

impl Scope {
    fn command(self, table: &str) -> String {
        let (percent, cold) = match self {
            Self::Quick => (1, false),
            Self::Hot => (10, false),
            Self::All => (1, true),
        };
        table_profile::statistics_command(table, percent, cold)
    }
}

struct TableProfileView {
    ctx: StudioContext,
    tables: Load<Vec<String>>,
    tables_cut: bool,
    table_select: Entity<SelectState<SearchableVec<String>>>,
    /// The picker is filled in the next frame, which has the window it needs.
    sync_tables: bool,
    table: Option<String>,
    details: Load<Option<TableDetails>>,
    volume: Load<Option<Volume>>,
    /// `None` when the answer held no column list.
    columns: Load<Option<Vec<Column>>>,
    sample: Sample,
    /// Profile queries still to run.
    queue: VecDeque<String>,
    profiles: BTreeMap<usize, ColumnProfile>,
    profile_error: Option<FetchError>,
    profile_grid: Option<Entity<SqllyDataTable>>,
    /// The masks the grid was made with.
    masks: SavedMasks,
    scope: Scope,
    statistics: Option<Entity<CommandPane>>,
    reading_tables: Option<CancelOnDrop>,
    reading: Vec<CancelOnDrop>,
    reading_profile: Option<CancelOnDrop>,
    _subscriptions: Vec<Subscription>,
}

impl TableProfileView {
    fn new(ctx: StudioContext, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let table_select = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::<String>::new()), None, window, cx)
                .searchable(true)
        });
        let subscriptions = vec![
            cx.subscribe(
                &table_select,
                |this: &mut Self, _, event: &SelectEvent<SearchableVec<String>>, cx| {
                    let SelectEvent::Confirm(table) = event;
                    if let Some(table) = table.clone() {
                        this.show_table(table, cx);
                    }
                },
            ),
            cx.observe_global::<PendingStudioTarget>(|this: &mut Self, cx| this.take_target(cx)),
        ];
        let mut view = Self {
            ctx,
            tables: Load::Idle,
            tables_cut: false,
            table_select,
            sync_tables: false,
            table: None,
            details: Load::Idle,
            volume: Load::Idle,
            columns: Load::Idle,
            sample: Sample::Rows(10_000),
            queue: VecDeque::new(),
            profiles: BTreeMap::new(),
            profile_error: None,
            profile_grid: None,
            masks: SavedMasks::default(),
            scope: Scope::Quick,
            statistics: None,
            reading_tables: None,
            reading: Vec::new(),
            reading_profile: None,
            _subscriptions: subscriptions,
        };
        view.load_tables(cx);
        view.take_target(cx);
        view
    }

    fn take_target(&mut self, cx: &mut Context<Self>) {
        if let Some(target) = take_studio_target(&self.ctx.profile, KustoStudioPage::Profile, cx) {
            self.show_table(target.name, cx);
        }
    }

    fn load_tables(&mut self, cx: &mut Context<Self>) {
        self.tables = Load::Loading;
        let ctx = self.ctx.clone();
        self.reading_tables = Some(kit::run_read(
            &ctx,
            ".show tables | project TableName | order by TableName asc",
            cx,
            |this: &mut Self, result, _| {
                this.reading_tables = None;
                this.tables = match result {
                    Ok(table) => {
                        this.tables_cut = table.truncated;
                        Load::Ready(
                            (0..table.rows.len())
                                .filter_map(|row| table.text(row, &["TableName"]))
                                .collect(),
                        )
                    }
                    Err(error) => Load::Error(error),
                };
                this.sync_tables = true;
            },
        ));
    }

    fn show_table(&mut self, table: String, cx: &mut Context<Self>) {
        // Dropping the guards stops the reads for the table shown before.
        self.reading.clear();
        self.reading_profile = None;
        self.queue.clear();
        self.profiles.clear();
        self.profile_error = None;
        self.profile_grid = None;
        self.details = Load::Loading;
        self.volume = Load::Loading;
        self.columns = Load::Loading;
        self.sample = Sample::Rows(10_000);
        self.scope = Scope::Quick;
        self.sync_tables = true;

        let ctx = self.ctx.clone();
        self.reading.push(kit::run_read(
            &ctx,
            table_profile::details_command(&table),
            cx,
            |this: &mut Self, result, _| {
                this.details = match result {
                    Ok(answer) => Load::Ready(table_profile::parse_details(&answer)),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        self.reading.push(kit::run_read(
            &ctx,
            table_profile::volume_command(&table),
            cx,
            |this: &mut Self, result, _| {
                this.volume = match result {
                    Ok(answer) => Load::Ready(table_profile::parse_volume(&answer)),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        self.reading.push(kit::run_read(
            &ctx,
            table_profile::columns_command(&table),
            cx,
            |this: &mut Self, result, cx| {
                this.columns = match result {
                    // A cut column list would hide columns without a word.
                    Ok(answer) if answer.truncated => Load::Ready(None),
                    Ok(answer) => Load::Ready(table_profile::parse_columns(&answer)),
                    Err(error) => Load::Error(error),
                };
                this.read_values(cx);
            },
        ));
        let title = localization::text("kusto_studio.table_profile.statistics_title");
        let command = self.scope.command(&table);
        self.statistics = Some(cx.new(|cx| {
            CommandPane::new(ctx, "kusto-table-statistics", title, command, cx).with_height(320.0)
        }));
        self.table = Some(table);
        cx.notify();
    }

    fn read_values(&mut self, cx: &mut Context<Self>) {
        self.profiles.clear();
        self.profile_error = None;
        self.profile_grid = None;
        self.queue = match (&self.table, self.columns.ready()) {
            (Some(table), Some(Some(columns))) => {
                table_profile::profile_queries(table, columns, self.sample).into()
            }
            _ => VecDeque::new(),
        };
        self.reading_profile = None;
        self.next_query(cx);
        cx.notify();
    }

    /// One query at a time, so a wide table does not flood the cluster.
    fn next_query(&mut self, cx: &mut Context<Self>) {
        let Some(query) = self.queue.pop_front() else {
            self.reading_profile = None;
            if !self.profiles.is_empty() {
                self.show_profiles(cx);
            }
            return;
        };
        let ctx = self.ctx.clone();
        self.reading_profile = Some(kit::run_read(
            &ctx,
            query,
            cx,
            |this: &mut Self, result, cx| {
                match result {
                    Ok(answer) => {
                        if let Some(Some(columns)) = this.columns.ready() {
                            let read = table_profile::parse_profile(&answer, columns);
                            this.profiles.extend(read);
                        }
                    }
                    Err(error) => {
                        this.profile_error.get_or_insert(error);
                    }
                }
                this.next_query(cx);
            },
        ));
    }

    /// Fill the grid, without the values of masked columns.
    fn show_profiles(&mut self, cx: &mut Context<Self>) {
        let profile = &self.ctx.profile;
        self.masks = saved_masks([profile]);
        let table = self.table.as_deref();
        let mut profiles = self.profiles.clone();
        for column in profiles.values_mut() {
            if table_column_is_masked(profile, None, table, &column.name) {
                hide_values(column);
            }
        }
        self.profile_grid = kit::grid(&profile_table(&profiles), cx);
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::take(&mut self.sync_tables) {
            return;
        }
        let names = self.tables.ready().cloned().unwrap_or_default();
        let known = self.table.clone().filter(|table| names.contains(table));
        self.table_select.update(cx, |state, cx| {
            state.set_items(SearchableVec::new(names), window, cx);
            match &known {
                Some(table) => state.set_selected_value(table, window, cx),
                None => state.set_selected_index(None, window, cx),
            }
        });
    }

    fn size_block(&self) -> AnyElement {
        let details = match &self.details {
            Load::Idle | Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(None) => {
                return warning(localization::text(
                    "kusto_studio.table_profile.details_missing",
                ));
            }
            Load::Ready(Some(details)) => details,
        };
        let ratio = table_profile::compression(details.original_bytes, details.stored_bytes);
        let hot_note = details.hot_rows.map(|rows| {
            localization::format(
                "kusto_studio.table_profile.hot_rows_note",
                &[("count", localization::count(rows))],
            )
        });
        let docs = [&details.folder, &details.docstring]
            .into_iter()
            .filter(|text| !text.is_empty())
            .cloned()
            .collect::<Vec<String>>()
            .join(" · ");
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .when(!docs.is_empty(), |d| d.child(note(docs)))
            .child(
                kit::card_row()
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.rows_card"),
                        reported(details.rows.map(localization::count)),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.original_size_card"),
                        reported(details.original_bytes.map(short_bytes_f64)),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.stored_size_card"),
                        reported(details.stored_bytes.map(short_bytes_f64)),
                        ratio.map(|ratio| {
                            localization::format(
                                "kusto_studio.table_profile.compression_note",
                                &[("ratio", localization::decimal(ratio, 1))],
                            )
                        }),
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.hot_size_card"),
                        reported(details.hot_stored_bytes.map(short_bytes_f64)),
                        hot_note,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.extents_card"),
                        reported(details.extents.map(localization::count)),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.retention_card"),
                        period(details.retention_days),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.hot_period_card"),
                        period(details.hot_days),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.oldest_load_card"),
                        reported(details.oldest.map(moment)),
                        None,
                        None,
                    ))
                    .child(kit::card(
                        localization::text("kusto_studio.table_profile.last_load_card"),
                        reported(details.newest.map(moment)),
                        None,
                        None,
                    )),
            )
            .child(note(localization::text(
                "kusto_studio.table_profile.details_age",
            )))
            .into_any_element()
    }

    fn values_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let columns = match &self.columns {
            Load::Idle | Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(None) => {
                return warning(localization::text(
                    "kusto_studio.table_profile.columns_missing",
                ));
            }
            Load::Ready(Some(columns)) => columns,
        };
        let running = self.reading_profile.is_some();
        let view = cx.entity().downgrade();
        let choice = segmented_control(
            "kusto-profile-sample",
            [
                (
                    Sample::Rows(10_000),
                    localization::text("kusto_studio.table_profile.sample_small"),
                ),
                (
                    Sample::Rows(100_000),
                    localization::text("kusto_studio.table_profile.sample_large"),
                ),
                (
                    Sample::WholeTable,
                    localization::text("kusto_studio.table_profile.sample_all"),
                ),
            ],
            self.sample,
            move |sample, _, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.sample = sample;
                    this.read_values(cx);
                });
            },
        );
        // Each query samples on its own, so the rows read can differ a little.
        let read = self.profiles.values().map(|p| p.rows).max().unwrap_or(0);
        let explained = match self.sample {
            Sample::Rows(_) => localization::format(
                "kusto_studio.table_profile.sampled_note",
                &[("count", localization::count(read))],
            ),
            Sample::WholeTable => localization::format(
                "kusto_studio.table_profile.whole_table_note",
                &[("count", localization::count(read))],
            ),
        };
        let unread: Vec<&str> = columns
            .iter()
            .enumerate()
            .filter(|(i, _)| !self.profiles.contains_key(i))
            .map(|(_, column)| column.name.as_str())
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(div().flex().flex_row().child(choice))
            .map(|d| {
                if running {
                    return d.child(kit::loading());
                }
                d.when(!self.profiles.is_empty(), |d| d.child(note(explained)))
                    .children(self.profile_error.as_ref().map(kit::error_block))
                    .when(!unread.is_empty(), |d| {
                        d.child(warning(localization::format(
                            "kusto_studio.table_profile.columns_not_read",
                            &[("columns", unread.join(", "))],
                        )))
                    })
                    .children(
                        self.profile_grid
                            .clone()
                            .map(|grid| div().h(px(Theme::scaled(360.0))).child(grid)),
                    )
            })
            .into_any_element()
    }

    fn statistics_block(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let choice = segmented_control(
            "kusto-statistics-scope",
            [
                (
                    Scope::Quick,
                    localization::text("kusto_studio.table_profile.scope_quick"),
                ),
                (
                    Scope::Hot,
                    localization::text("kusto_studio.table_profile.scope_hot"),
                ),
                (
                    Scope::All,
                    localization::text("kusto_studio.table_profile.scope_all"),
                ),
            ],
            self.scope,
            move |scope, _, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.scope = scope;
                    if let (Some(table), Some(pane)) = (&this.table, &this.statistics) {
                        let command = scope.command(table);
                        pane.update(cx, |pane, cx| pane.set_command(command, cx));
                    }
                    cx.notify();
                });
            },
        );
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(div().flex().flex_row().child(choice))
            .child(note(localization::text(
                "kusto_studio.table_profile.statistics_note",
            )))
            .children(self.statistics.clone())
            .into_any_element()
    }

    fn forecast_block(&self) -> AnyElement {
        let volume = match &self.volume {
            Load::Idle | Load::Loading => return kit::loading(),
            Load::Error(error) => return kit::error_block(error),
            Load::Ready(volume) => *volume,
        };
        let details = match &self.details {
            Load::Idle | Load::Loading => return kit::loading(),
            Load::Ready(Some(details)) => details,
            Load::Ready(None) | Load::Error(_) => {
                return note(localization::text(
                    "kusto_studio.table_profile.forecast_no_size",
                ));
            }
        };
        let Some(volume) = volume else {
            return note(localization::text(
                "kusto_studio.table_profile.forecast_no_volume",
            ));
        };
        let input = SizeInput {
            original_bytes_per_day: volume.original_bytes_per_day,
            compression: volume.original_bytes_per_day / volume.stored_bytes_per_day,
            retention_days: table_profile::limit_days(details.retention_days),
            hot_days: table_profile::limit_days(details.hot_days),
            current_bytes: match details.stored_bytes {
                Some(bytes) => bytes,
                None => {
                    return note(localization::text(
                        "kusto_studio.table_profile.forecast_no_size",
                    ));
                }
            },
            current_age_days: details
                .oldest
                .map(|oldest| (Utc::now() - oldest).num_seconds().max(0) as f64 / 86_400.0),
        };
        let Some(forecast) = table_profile::forecast_size(&input, &FORECAST_DAYS) else {
            return note(localization::text(
                "kusto_studio.table_profile.forecast_no_volume",
            ));
        };
        let cards = forecast.points.iter().map(|(days, bytes)| {
            kit::card(
                localization::format(
                    "kusto_studio.table_profile.forecast_card",
                    &[("days", localization::count(*days))],
                ),
                about(*bytes),
                None,
                None,
            )
        });
        let steady = forecast.steady_bytes.map(|bytes| {
            kit::card(
                localization::text("kusto_studio.table_profile.steady_card"),
                about(bytes),
                None,
                None,
            )
        });
        let steady_hot = forecast.steady_hot_bytes.map(|bytes| {
            kit::card(
                localization::text("kusto_studio.table_profile.steady_hot_card"),
                about(bytes),
                None,
                None,
            )
        });
        div()
            .flex()
            .flex_col()
            .gap(px(Theme::scaled(8.0)))
            .child(note(localization::text(
                "kusto_studio.table_profile.forecast_note",
            )))
            .child(
                kit::card_row()
                    .children(cards)
                    .children(steady)
                    .children(steady_hot),
            )
            .child(note(localization::format(
                "kusto_studio.table_profile.forecast_inputs",
                &[
                    ("volume", short_bytes_f64(volume.original_bytes_per_day)),
                    ("measured", days_text(volume.days)),
                    ("ratio", localization::decimal(input.compression, 1)),
                    ("retention", period(details.retention_days)),
                    ("hot", period(details.hot_days)),
                    ("current", short_bytes_f64(input.current_bytes)),
                ],
            )))
            .when(details.retention_days.is_none(), |d| {
                d.child(warning(localization::text(
                    "kusto_studio.table_profile.forecast_no_retention",
                )))
            })
            .into_any_element()
    }
}

impl Render for TableProfileView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        if self.profile_grid.is_some() && self.masks != saved_masks([&self.ctx.profile]) {
            self.show_profiles(cx);
        }
        let s = Theme::scaled;
        let picker = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                div()
                    .w(px(s(360.0)))
                    .child(Select::new(&self.table_select).small().placeholder(
                        localization::text("kusto_studio.table_profile.pick_table_placeholder"),
                    )),
            )
            .when_some(self.table.clone(), |d, table| {
                d.child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(table.clone()),
                )
                .child(
                    Button::new("kusto-profile-refresh")
                        .small()
                        .outline()
                        .label(localization::text(
                            "kusto_studio.table_profile.refresh_button",
                        ))
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.show_table(table.clone(), cx)),
                        ),
                )
            });
        let problem = match &self.tables {
            Load::Error(error) => Some(kit::error_block(error)),
            Load::Ready(_) if self.tables_cut => Some(warning(localization::text(
                "kusto_studio.table_profile.tables_cut",
            ))),
            _ => None,
        };
        let mut page = kit::page(
            "kusto-studio-table-profile",
            localization::text("kusto_studio.table_profile.title"),
            localization::text("kusto_studio.table_profile.summary"),
        )
        .child(picker)
        .children(problem);
        if self.table.is_none() {
            return page.child(note(localization::text(
                "kusto_studio.table_profile.nothing_picked",
            )));
        }
        page = page
            .child(self.size_block())
            .child(heading(localization::text(
                "kusto_studio.table_profile.values_title",
            )))
            .child(self.values_block(cx))
            .child(self.statistics_block(cx))
            .child(heading(localization::text(
                "kusto_studio.table_profile.forecast_title",
            )))
            .child(self.forecast_block());
        page
    }
}

fn heading(text: String) -> AnyElement {
    div()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .child(text)
        .into_any_element()
}

fn reported(value: Option<String>) -> String {
    value.unwrap_or_else(|| localization::text("kusto_studio.table_profile.not_reported"))
}

fn about(bytes: f64) -> String {
    localization::format(
        "kusto_studio.table_profile.about_size",
        &[("size", short_bytes_f64(bytes))],
    )
}

fn moment(at: DateTime<Utc>) -> String {
    at.format("%Y-%m-%d %H:%M UTC").to_string()
}

fn days_text(days: f64) -> String {
    let decimals = usize::from((days - days.round()).abs() > 0.05);
    localization::format(
        "kusto_studio.table_profile.days_value",
        &[("days", localization::decimal(days, decimals))],
    )
}

/// A policy's period: not reported, without an end, or days.
fn period(days: Option<f64>) -> String {
    if days.is_some() && table_profile::limit_days(days).is_none() {
        return localization::text("kusto_studio.table_profile.no_limit");
    }
    reported(days.map(days_text))
}

/// Leave only the counts of a masked column.
fn hide_values(column: &mut ColumnProfile) {
    let values = column.min.iter_mut().chain(&mut column.max);
    for value in values.chain(column.top.iter_mut().map(|(value, _)| value)) {
        *value = MASKED_CELL.to_string();
    }
    column.shortest = None;
    column.longest = None;
}

fn profile_table(profiles: &BTreeMap<usize, ColumnProfile>) -> RawTable {
    let text = |value: &Option<String>| match value {
        Some(value) => CellValue::String(value.clone()),
        None => CellValue::Null,
    };
    let number = |value: Option<i64>| value.map_or(CellValue::Null, CellValue::I64);
    let rows = profiles
        .values()
        .map(|p| {
            let missing = if p.rows > 0 {
                let percent = p.missing as f64 / p.rows as f64 * 100.0;
                CellValue::F64((percent * 10.0).round() / 10.0)
            } else {
                CellValue::Null
            };
            let top: Vec<String> = p
                .top
                .iter()
                .map(|(value, count)| format!("{value} ({})", localization::count(*count)))
                .collect();
            vec![
                CellValue::String(p.name.clone()),
                CellValue::String(p.data_type.clone()),
                CellValue::I64(p.missing),
                missing,
                CellValue::I64(p.distinct),
                text(&p.min),
                text(&p.max),
                number(p.shortest),
                number(p.longest),
                CellValue::String(top.join(", ")),
            ]
        })
        .collect();
    let mut table = text_table(
        vec![
            localization::text("kusto_studio.table_profile.column_header"),
            localization::text("kusto_studio.table_profile.type_header"),
            localization::text("kusto_studio.table_profile.missing_header"),
            localization::text("kusto_studio.table_profile.missing_share_header"),
            localization::text("kusto_studio.table_profile.distinct_header"),
            localization::text("kusto_studio.table_profile.min_header"),
            localization::text("kusto_studio.table_profile.max_header"),
            localization::text("kusto_studio.table_profile.shortest_header"),
            localization::text("kusto_studio.table_profile.longest_header"),
            localization::text("kusto_studio.table_profile.top_header"),
        ],
        rows,
    );
    // Numbers sort as numbers.
    for i in [2, 4, 7, 8] {
        table.columns[i].data_type = "long".to_string();
    }
    table.columns[3].data_type = "real".to_string();
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_period_never_turns_missing_into_forever() {
        let missing = period(None);
        let forever = period(Some(365_000.0));
        assert_ne!(missing, forever);
        assert!(period(Some(30.0)).contains("30"));
    }

    #[test]
    fn the_wider_statistics_are_only_read_on_request() {
        assert!(Scope::Quick.command("T").contains("samplepercent = 1,"));
        assert!(Scope::Quick.command("T").contains("hotcache"));
        assert!(Scope::All.command("T").contains("scope = \"all\""));
    }

    #[test]
    fn a_masked_column_keeps_only_its_counts() {
        let mut column = ColumnProfile {
            name: "Email".to_string(),
            data_type: "string".to_string(),
            rows: 3,
            missing: 0,
            distinct: 2,
            min: Some("ann@x.org".to_string()),
            max: Some("bob@x.org".to_string()),
            shortest: Some(9),
            longest: Some(9),
            top: vec![("ann@x.org".to_string(), 2), ("bob@x.org".to_string(), 1)],
        };
        hide_values(&mut column);
        let table = profile_table(&BTreeMap::from([(0, column)]));
        let shown = format!("{:?}", table.rows[0]);
        assert!(!shown.contains("x.org"), "{shown}");
        assert_eq!(table.rows[0][4], CellValue::I64(2));
        assert_eq!(table.rows[0][7], CellValue::Null);
        assert_eq!(table.rows[0][8], CellValue::Null);
    }

    #[test]
    fn an_empty_sample_has_no_share_of_missing_values() {
        let profile = ColumnProfile {
            name: "a".to_string(),
            data_type: "int".to_string(),
            rows: 0,
            missing: 0,
            distinct: 0,
            min: None,
            max: None,
            shortest: None,
            longest: None,
            top: Vec::new(),
        };
        let table = profile_table(&BTreeMap::from([(0, profile)]));
        assert_eq!(table.rows[0].len(), table.columns.len());
        assert_eq!(table.rows[0][3], CellValue::Null);
    }

    #[test]
    fn the_share_of_missing_values_is_a_number() {
        let profile = ColumnProfile {
            name: "a".to_string(),
            data_type: "int".to_string(),
            rows: 3,
            missing: 1,
            distinct: 2,
            min: None,
            max: None,
            shortest: None,
            longest: None,
            top: Vec::new(),
        };
        let table = profile_table(&BTreeMap::from([(0, profile)]));
        assert_eq!(table.rows[0][3], CellValue::F64(33.3));
        assert_eq!(table.columns[3].data_type, "real");
    }
}
