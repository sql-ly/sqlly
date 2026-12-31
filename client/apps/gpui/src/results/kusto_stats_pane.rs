//! The Kusto Stats output tab (execution profiler): records each Kusto run's
//! server statistics into the pane's [`ProfileHistory`] and paints the
//! grouped key/value table, the Compare (A/B) controls, caveats and
//! recommendations. The pure model lives in [`super::kusto_stats`].

use super::kusto_stats::{self, ProfileHistory, ProfiledRun, RunOutcome, RunTarget, StatTable};
use super::*;
use crate::tooltip::AppTooltip as _;
use gpui_component::menu::{DropdownMenu as _, PopupMenuItem};

/// Stats-tab state carried by a [`ResultsView`]. The history outlives
/// individual runs (it is what Compare picks from); `active` tracks whether
/// the tab is the one on screen.
#[derive(Debug, Default)]
pub(crate) struct KustoStatsTab {
    pub history: ProfileHistory,
    pub active: bool,
    /// `run_generation` of the run already recorded, so a run that reports
    /// both an error and a completion is recorded once.
    recorded_generation: Option<u64>,
    /// The painted table, kept until the history or the language changes:
    /// the pane repaints on every hover, and building the table sorts a
    /// median per metric.
    table_cache: std::cell::RefCell<Option<StatTableCache>>,
}

#[derive(Debug)]
struct StatTableCache {
    history_revision: u64,
    language_revision: u64,
    table: std::rc::Rc<StatTable>,
}

impl KustoStatsTab {
    /// The table for the latest run, built once per history change.
    fn table(&self) -> Option<std::rc::Rc<StatTable>> {
        let history = &self.history;
        let latest = history.latest()?;
        let key = (history.revision(), crate::localization::chrome_revision());
        let mut cache = self.table_cache.borrow_mut();
        if let Some(cached) = cache.as_ref()
            && (cached.history_revision, cached.language_revision) == key
        {
            return Some(cached.table.clone());
        }
        let same = history.runs_like(latest);
        let table = std::rc::Rc::new(kusto_stats::build_table(latest, history.baseline(), &same));
        *cache = Some(StatTableCache {
            history_revision: key.0,
            language_revision: key.1,
            table: table.clone(),
        });
        Some(table)
    }
}

/// Debug builds only: `SQLLY_DEBUG_KUSTO_STATS=<path to a
/// QueryResourceConsumption JSON file>` treats every run as a Kusto run and
/// supplies that file's statistics when the server sent none, so the Stats
/// tab can be screenshotted without a cluster. Compiled out of release and
/// test builds.
#[cfg(all(debug_assertions, not(test), not(target_arch = "wasm32")))]
fn debug_fixture_statistics() -> Option<&'static sqlly_core::ServerStatistics> {
    static FIXTURE: std::sync::OnceLock<Option<sqlly_core::ServerStatistics>> =
        std::sync::OnceLock::new();
    FIXTURE
        .get_or_init(|| {
            let path = std::env::var_os("SQLLY_DEBUG_KUSTO_STATS")?;
            let raw = std::fs::read_to_string(path).ok()?;
            Some(sqlly_engines::kusto::format::parse_resource_consumption(
                raw.trim(),
            ))
        })
        .as_ref()
}

#[cfg(not(all(debug_assertions, not(test), not(target_arch = "wasm32"))))]
fn debug_fixture_statistics() -> Option<&'static sqlly_core::ServerStatistics> {
    None
}

const LABEL_WIDTH: f32 = 230.0;
const VALUE_WIDTH: f32 = 150.0;
/// Room for a whole mono GUID (36 characters).
const REQUEST_ID_WIDTH: f32 = 320.0;

impl ResultsView {
    /// True when the shown results came from a Kusto (KQL) connection.
    pub(crate) fn has_kusto_results(&self) -> bool {
        self.source_db_type.is_some_and(|db| db.is_kql()) || debug_fixture_statistics().is_some()
    }

    /// Remember the finished run for the Stats tab. Called on Completed,
    /// Error and Cancelled; a run is recorded once, an error after the
    /// record only downgrades its outcome.
    pub(super) fn record_kusto_run(&mut self, outcome: RunOutcome) {
        if !self.has_kusto_results() {
            return;
        }
        if self.kusto_stats.recorded_generation == Some(self.run_generation) {
            if outcome == RunOutcome::Failed {
                self.kusto_stats.history.mark_latest_failed();
            }
            return;
        }
        self.kusto_stats.recorded_generation = Some(self.run_generation);
        let mut stats = self
            .server_statistics
            .clone()
            .or_else(|| debug_fixture_statistics().cloned());
        if let Some(stats) = stats.as_mut()
            && stats.client_duration_ms.is_none()
        {
            // SQLLY's own wall clock for the request, when the engine did
            // not stamp one.
            stats.client_duration_ms = self.response_finished_ms.map(|ms| ms as f64);
        }
        let at = self.completed_wall.unwrap_or_else(SystemTime::now);
        let text = self.query_sql.clone().unwrap_or_default();
        // Where the run went, so a rerun of the same text on another
        // cluster or database is not averaged into this one.
        let target = self
            .layout_scope
            .as_ref()
            .map(|scope| RunTarget {
                // Layout scopes may carry no profile id: the server (and
                // port) names the cluster just as well.
                connection_id: if !scope.connection_id.is_empty() {
                    scope.connection_id.clone()
                } else if scope.server.is_empty() {
                    String::new()
                } else {
                    format!("{}:{}", scope.server, scope.port)
                },
                database: scope.database.clone(),
            })
            .unwrap_or_default();
        self.kusto_stats
            .history
            .record(at, &text, outcome, stats, target);
    }

    /// The client duration the Stats tab shows for this run (the engine's
    /// stamp, else SQLLY's wall clock to the response), whole milliseconds.
    /// The run history strip uses it for Kusto runs so both agree.
    pub(super) fn kusto_client_duration_ms(&self) -> Option<u64> {
        if !self.has_kusto_results() {
            return None;
        }
        self.server_statistics
            .as_ref()
            .or_else(|| debug_fixture_statistics())
            .and_then(|stats| stats.client_duration_ms)
            .map(|ms| ms.max(0.0).round() as u64)
            .or(self.response_finished_ms)
    }

    /// What the cluster reported about the run shown here.
    pub(crate) fn kusto_run_statistics(&self) -> Option<&sqlly_core::ServerStatistics> {
        self.has_kusto_results()
            .then_some(self.server_statistics.as_ref())
            .flatten()
    }

    /// Statistics that arrive after the run was recorded replace the
    /// recorded ones.
    pub(super) fn update_recorded_kusto_statistics(&mut self) {
        if self.kusto_stats.recorded_generation == Some(self.run_generation)
            && let Some(stats) = self.server_statistics.clone()
        {
            self.kusto_stats.history.replace_latest_stats(stats);
        }
    }

    pub(super) fn kusto_stats_chrome_caption(&self) -> String {
        chrome_tab_caption(OutputPanelTab::KustoStats.label(), 0)
    }

    /// The Stats tab-bar button.
    pub(super) fn render_kusto_stats_tab(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let is_active = self.active_output_tab() == OutputPanelTab::KustoStats;
        self.tab_button(
            "kusto-stats-tab",
            self.kusto_stats_chrome_caption(),
            is_active,
            OutputPanelTab::KustoStats.tooltip(),
            |this, cx| this.select_output_tab(OutputPanelTab::KustoStats, cx),
            cx,
        )
    }

    fn copy_kusto_raw_statistics(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use gpui_component::WindowExt as _;
        let Some(raw) = self
            .kusto_stats
            .history
            .latest()
            .and_then(|r| r.stats.as_ref())
            .map(|s| s.raw_json.clone())
            .filter(|raw| !raw.trim().is_empty())
        else {
            return;
        };
        let pretty = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or(raw);
        cx.write_to_clipboard(gpui::ClipboardItem::new_string(pretty));
        window.push_notification(
            gpui_component::notification::Notification::success(crate::localization::text(
                "results.kusto_stats.toolbar.copy_raw_done",
            )),
            cx,
        );
    }

    fn export_kusto_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let history = &self.kusto_stats.history;
        let Some(latest) = history.latest() else {
            return;
        };
        let mut runs: Vec<(&str, &ProfiledRun)> = Vec::new();
        if let Some(a) = history.baseline() {
            runs.push(("A", a));
            runs.push(("B", latest));
        } else {
            runs.push(("latest", latest));
        }
        let json = kusto_stats::redacted_profile_json(
            &runs,
            history.include_query_in_export,
            SystemTime::now(),
        );
        let bytes = json.into_bytes();
        let filename = "kusto-profile.json";
        #[cfg(not(target_arch = "wasm32"))]
        {
            let rx = cx.prompt_for_new_path(std::path::Path::new("."), Some(filename));
            cx.spawn_in(window, async move |this, cx| {
                if let Ok(Ok(Some(path))) = rx.await
                    && let Err(message) = write_export_bytes(&path, &bytes, false)
                {
                    let _ = this.update_in(cx, |this, window, cx| {
                        this.note_export_write_failed(message, window, cx);
                    });
                }
            })
            .detach();
        }
        #[cfg(target_arch = "wasm32")]
        if let Err(message) = crate::browser_download::download_bytes(filename, &bytes) {
            self.note_export_write_failed(message, window, cx);
        }
    }

    /// The Stats pane in the output panel's content area.
    pub(super) fn render_kusto_stats_pane(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let s = Theme::scaled;
        let history = &self.kusto_stats.history;
        let mut pane = div()
            .id("kusto-stats-pane")
            .size_full()
            .overflow_y_scroll()
            .px(px(s(12.0)))
            .py(px(s(8.0)))
            .flex()
            .flex_col()
            .gap(px(s(8.0)))
            .text_size(px(Theme::font_size()))
            .text_color(Theme::text());

        let Some(latest) = history.latest() else {
            let note = if self.is_running {
                crate::localization::text("results.kusto_stats.state.running")
            } else {
                crate::localization::text("results.kusto_stats.state.no_run")
            };
            return pane
                .child(div().text_color(Theme::text_dim()).child(note))
                .into_any_element();
        };

        pane = pane.child(self.render_kusto_stats_toolbar(latest, cx));

        let baseline = history.baseline();
        let caption = crate::localization::format(
            "results.kusto_stats.caption.latest_run",
            &[
                ("run_number", latest.number.to_string()),
                ("run_time", format_run_clock(latest.finished_at)),
            ],
        );
        pane = pane.child(div().text_color(Theme::text_dim()).child(caption));

        if self.is_running {
            pane = pane.child(div().text_color(Theme::text_dim()).child(
                crate::localization::text("results.kusto_stats.state.running_previous"),
            ));
        }

        // State notes: no statistics, failed, partial.
        let mut notes: Vec<String> = Vec::new();
        if let Some(reason) = kusto_stats::no_stats_reason(latest) {
            notes.push(reason.text());
        } else {
            if latest.outcome == RunOutcome::Failed {
                notes.push(crate::localization::text(
                    "results.kusto_stats.state.failed",
                ));
            }
            if kusto_stats::is_partial(latest) {
                notes.push(crate::localization::text(
                    "results.kusto_stats.state.partial",
                ));
            }
        }
        let mut warnings: Vec<String> = Vec::new();
        if let Some(a) = baseline {
            warnings.extend(
                kusto_stats::compare_caveats(a, latest)
                    .into_iter()
                    .map(|c| c.text()),
            );
        }
        for note in notes {
            pane = pane.child(div().text_color(Theme::text_dim()).child(note));
        }
        for warning in warnings {
            pane = pane.child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(s(6.0)))
                    .child(
                        Icon::new(gpui_component::IconName::TriangleAlert)
                            .size(px(s(12.0)))
                            .text_color(Theme::warning()),
                    )
                    .child(warning),
            );
        }

        let has_table = latest.stats.is_some() || baseline.is_some_and(|a| a.stats.is_some());
        if has_table && let Some(table) = self.kusto_stats.table() {
            pane = pane.child(render_stat_table(&table, baseline, latest));
        }

        pane = pane.child(self.render_kusto_recommendations(latest, cx));
        pane.into_any_element()
    }

    fn render_kusto_stats_toolbar(
        &self,
        latest: &ProfiledRun,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let s = Theme::scaled;
        let history = &self.kusto_stats.history;
        let entity = cx.entity();
        let compare_label = match history.baseline() {
            Some(a) => crate::localization::format(
                "results.kusto_stats.toolbar.compare_selected",
                &[
                    ("run_number", a.number.to_string()),
                    ("run_time", format_run_clock(a.finished_at)),
                ],
            ),
            None => crate::localization::text("results.kusto_stats.toolbar.compare_menu_none"),
        };
        let selected = history.baseline().map(|a| a.number);
        let options: Vec<(u64, String)> = history
            .earlier_runs()
            .map(|run| {
                let label = if run.query_hash == latest.query_hash {
                    crate::localization::format(
                        "results.kusto_stats.toolbar.compare_item",
                        &[
                            ("run_number", run.number.to_string()),
                            ("run_time", format_run_clock(run.finished_at)),
                        ],
                    )
                } else {
                    crate::localization::format(
                        "results.kusto_stats.toolbar.compare_item_other_query",
                        &[
                            ("run_number", run.number.to_string()),
                            ("run_time", format_run_clock(run.finished_at)),
                        ],
                    )
                };
                (run.number, label)
            })
            .collect();
        let no_earlier = options.is_empty();
        let has_raw = latest
            .stats
            .as_ref()
            .is_some_and(|st| !st.raw_json.trim().is_empty());
        let include_query = history.include_query_in_export;

        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(px(s(8.0)))
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .child(crate::localization::text(
                        "results.kusto_stats.toolbar.compare_label",
                    )),
            )
            .child({
                let entity = entity.clone();
                Button::new("kusto-stats-compare")
                    .small()
                    .outline()
                    .label(compare_label)
                    .disabled(no_earlier)
                    .app_tooltip_text(if no_earlier {
                        crate::localization::text(
                            "results.kusto_stats.toolbar.compare_disabled_tooltip",
                        )
                    } else {
                        crate::localization::text("results.kusto_stats.toolbar.compare_tooltip")
                    })
                    .dropdown_menu(move |menu, _, _| {
                        let none_entity = entity.clone();
                        let mut menu = menu.item(
                            PopupMenuItem::new(crate::localization::text(
                                "results.kusto_stats.toolbar.compare_menu_none",
                            ))
                            .checked(selected.is_none())
                            .on_click(move |_ev, _window, app| {
                                none_entity.update(app, |v, cx| {
                                    v.kusto_stats.history.set_compare(None);
                                    cx.notify();
                                });
                            }),
                        );
                        for (number, label) in options.iter().cloned() {
                            let entity = entity.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label)
                                    .checked(selected == Some(number))
                                    .on_click(move |_ev, _window, app| {
                                        entity.update(app, |v, cx| {
                                            v.kusto_stats.history.set_compare(Some(number));
                                            cx.notify();
                                        });
                                    }),
                            );
                        }
                        menu
                    })
            })
            .when(no_earlier, |row| {
                // The disabled button's ink is the only other cue, and it is
                // faint in dark themes: say what to do in readable text.
                row.child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(crate::localization::text(
                            "results.kusto_stats.toolbar.compare_disabled_note",
                        )),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("kusto-stats-copy-raw")
                    .small()
                    .ghost()
                    .label(crate::localization::text(
                        "results.kusto_stats.toolbar.copy_raw",
                    ))
                    .disabled(!has_raw)
                    .app_tooltip_text(crate::localization::text(
                        "results.kusto_stats.toolbar.copy_raw_tooltip",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.copy_kusto_raw_statistics(window, cx);
                    })),
            )
            .child(
                Button::new("kusto-stats-export")
                    .small()
                    .ghost()
                    .label(crate::localization::text(
                        "results.kusto_stats.toolbar.export",
                    ))
                    .app_tooltip_text(crate::localization::text(
                        "results.kusto_stats.toolbar.export_tooltip",
                    ))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.export_kusto_profile(window, cx);
                    })),
            )
            .child(
                Checkbox::new("kusto-stats-include-query")
                    .checked(include_query)
                    .label(crate::localization::text(
                        "results.kusto_stats.toolbar.include_query",
                    ))
                    .tab_stop(true)
                    .on_click(move |checked: &bool, _window, app| {
                        let checked = *checked;
                        entity.update(app, |v, cx| {
                            v.kusto_stats.history.include_query_in_export = checked;
                            cx.notify();
                        });
                    }),
            )
            .into_any_element()
    }

    fn render_kusto_recommendations(
        &self,
        latest: &ProfiledRun,
        _cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let s = Theme::scaled;
        // Evaluated when the run was recorded; painting only reads them.
        let recs = &latest.recommendations;
        let mut section =
            div()
                .flex()
                .flex_col()
                .gap(px(s(6.0)))
                .pt(px(s(8.0)))
                .border_t_1()
                .border_color(Theme::border())
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(
                    crate::localization::text("results.kusto_stats.recommendations.heading"),
                ));
        if recs.is_empty() {
            section = section.child(div().text_color(Theme::text_dim()).child(
                crate::localization::text("results.kusto_stats.recommendations.none"),
            ));
        }
        for (i, rec) in recs.iter().enumerate() {
            let url = rec.rule.doc_url();
            let mut item = div()
                .flex()
                .flex_col()
                .gap(px(s(2.0)))
                .pb(px(s(4.0)))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::MEDIUM)
                        .child(rec.rule.title()),
                )
                .child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(rec.rule.rationale()),
                );
            for evidence in &rec.evidence {
                item = item.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(px(s(6.0)))
                        .text_color(Theme::text_dim())
                        .child(
                            Icon::new(gpui_component::IconName::ChevronRight)
                                .size(px(s(10.0)))
                                .text_color(Theme::text_dim()),
                        )
                        .child(evidence.text()),
                );
            }
            item = item.child(
                div().child(
                    Button::new(("kusto-stats-doc-link", i))
                        .link()
                        .xsmall()
                        .label(crate::localization::text(
                            "results.kusto_stats.recommendations.doc_link",
                        ))
                        .app_tooltip_text(url.to_string())
                        .on_click(move |_, _, _| {
                            let _ = crate::browser_open::open_in_browser(url);
                        }),
                ),
            );
            section = section.child(item);
        }
        section
            .child(
                div()
                    .text_color(Theme::text_dim())
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .child(crate::localization::text(
                        "results.kusto_stats.recommendations.disclaimer",
                    )),
            )
            .into_any_element()
    }
}

/// One value cell: right-aligned, mono for data (status words stay sans),
/// muted "Not reported" when missing. `slot` tells the table's columns apart
/// (element ids); `single` is true when the value is the table's only column.
fn value_cell(
    metric: kusto_stats::Metric,
    value: Option<String>,
    slot: usize,
    single: bool,
) -> gpui::AnyElement {
    let s = Theme::scaled;
    let is_request_id = metric == kusto_stats::Metric::RequestId;
    let width = value_width(metric, single);
    let cell = div()
        .w(px(s(width)))
        .flex_none()
        .flex()
        .justify_end()
        .whitespace_nowrap()
        .overflow_hidden();
    match value {
        // The client request ID is what goes into a support case or
        // `.show queries`: both ends stay readable (middle ellipsis), the
        // tooltip has it whole and a click copies it.
        Some(v) if is_request_id => {
            let shown = kusto_stats::middle_ellipsis(&v, request_id_chars(width));
            let full = v.clone();
            cell.id(("kusto-stats-request-id", slot))
                .cursor_pointer()
                .font_family(Theme::editor_font_family())
                .app_tooltip_text(v)
                .on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(full.clone()));
                })
                .child(shown)
                .into_any_element()
        }
        Some(v) if metric == kusto_stats::Metric::Status => cell.child(v).into_any_element(),
        Some(v) => cell
            .font_family(Theme::editor_font_family())
            .child(v)
            .into_any_element(),
        None => cell
            .text_color(Theme::text_dim())
            .child(not_reported_text())
            .into_any_element(),
    }
}

/// A value column's unscaled width. A lone request ID gets room for a whole
/// GUID; beside other columns (Compare, Median) every cell keeps the shared
/// column width, so run A's ID never pushes run B's into the Δ column.
fn value_width(metric: kusto_stats::Metric, single: bool) -> f32 {
    if metric == kusto_stats::Metric::RequestId && single {
        REQUEST_ID_WIDTH
    } else {
        VALUE_WIDTH
    }
}

/// How many mono characters fit a value column `width` (unscaled) wide.
fn request_id_chars(width: f32) -> usize {
    // Mono advance is about 0.6 em; a little slack keeps the last glyph
    // clear of the clip edge.
    let advance = Theme::font_size() * 0.62;
    ((Theme::scaled(width) / advance).floor() as usize).max(8)
}

/// The Δ cell: a real change in normal ink, an unchanged value as a muted
/// dash, nothing when either run did not report the value.
fn delta_cell(delta: Option<kusto_stats::Delta>) -> gpui::Div {
    let s = Theme::scaled;
    let cell = div()
        .w(px(s(VALUE_WIDTH)))
        .flex_none()
        .flex()
        .justify_end()
        .font_family(Theme::editor_font_family());
    match delta {
        Some(d) if d.changed => cell.text_color(Theme::text()).child(d.text),
        Some(d) => cell.text_color(Theme::text_dim()).child(d.text),
        None => cell,
    }
}

fn not_reported_text() -> String {
    crate::localization::text("results.kusto_stats.not_reported")
}

fn header_cell(text: String) -> gpui::Div {
    let s = Theme::scaled;
    div()
        .w(px(s(VALUE_WIDTH)))
        .flex_none()
        .flex()
        .justify_end()
        .text_color(Theme::text_dim())
        .child(text)
}

fn render_stat_table(
    table: &StatTable,
    baseline: Option<&ProfiledRun>,
    latest: &ProfiledRun,
) -> gpui::AnyElement {
    let s = Theme::scaled;
    let row_h = px(Theme::row_height());
    let mut body = div().flex().flex_col();

    if table.comparing || table.median_runs.is_some() {
        let mut header = div()
            .flex()
            .flex_row()
            .items_center()
            .h(row_h)
            .gap(px(s(12.0)))
            .child(div().w(px(s(LABEL_WIDTH))).flex_none());
        if let Some(a) = baseline {
            header = header
                .child(header_cell(crate::localization::format(
                    "results.kusto_stats.column.run_a",
                    &[("run_number", a.number.to_string())],
                )))
                .child(header_cell(crate::localization::format(
                    "results.kusto_stats.column.run_b",
                    &[("run_number", latest.number.to_string())],
                )))
                .child(header_cell(crate::localization::text(
                    "results.kusto_stats.column.delta",
                )));
        } else {
            header = header.child(header_cell(crate::localization::text(
                "results.kusto_stats.column.latest",
            )));
        }
        if let Some(n) = table.median_runs {
            header = header.child(header_cell(crate::localization::format(
                "results.kusto_stats.column.median",
                &[("run_count", n.to_string())],
            )));
        }
        body = body.child(header);
    }

    for (gi, group) in table.groups.iter().enumerate() {
        let mut section = div()
            .flex()
            .flex_col()
            .when(
                gi > 0 || table.comparing || table.median_runs.is_some(),
                |d| d.border_t_1().border_color(Theme::border()),
            )
            .pt(px(s(4.0)))
            .pb(px(s(2.0)))
            .child(
                div()
                    .h(row_h)
                    .flex()
                    .items_center()
                    .text_color(Theme::text_dim())
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(group.title.clone()),
            )
            .children(group.notes.iter().map(|note| {
                div()
                    .pb(px(s(2.0)))
                    .whitespace_normal()
                    .text_size(px(Theme::font_size_ratio(0.9)))
                    .text_color(Theme::text_dim())
                    .child(note.clone())
            }));
        for row in &group.rows {
            // A hover tint carries the eye from label to value across the
            // gap between the two columns.
            let mut line = div()
                .flex()
                .flex_row()
                .items_center()
                .rounded(px(s(3.0)))
                .hover(|style| style.bg(Theme::row_hover()))
                .h(row_h)
                .gap(px(s(12.0)))
                .child(
                    div()
                        .w(px(s(LABEL_WIDTH)))
                        .flex_none()
                        .overflow_hidden()
                        .child(row.label.clone()),
                );
            let single = row.baseline.is_none() && row.median.is_none();
            if let Some(a) = row.baseline.clone() {
                line = line
                    .child(value_cell(row.metric, a, 0, false))
                    .child(value_cell(row.metric, row.value.clone(), 1, false))
                    .child(delta_cell(row.delta.clone()));
            } else {
                line = line.child(value_cell(row.metric, row.value.clone(), 1, single));
            }
            if let Some(m) = row.median.clone() {
                line = line.child(value_cell(row.metric, m, 2, false));
            }
            section = section.child(line);
        }
        body = body.child(section);
    }
    body.into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Compare and Median columns line up with their headers on every row,
    /// the request ID row included.
    #[test]
    fn request_id_keeps_the_shared_column_width_beside_other_columns() {
        assert_eq!(
            value_width(kusto_stats::Metric::RequestId, false),
            VALUE_WIDTH
        );
        assert_eq!(
            value_width(kusto_stats::Metric::RequestId, true),
            REQUEST_ID_WIDTH
        );
        assert_eq!(value_width(kusto_stats::Metric::Status, true), VALUE_WIDTH);
    }
}
