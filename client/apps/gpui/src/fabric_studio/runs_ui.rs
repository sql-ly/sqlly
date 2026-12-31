//! Job runs across workspaces and over time: the view, scope and period
//! controls, the kept-history line, per-workspace load outcomes, the
//! Scheduled view and the scoped loads behind them. Loads run only on a
//! click; nothing polls.

use std::hash::{Hash, Hasher};

use sqlly_datatable::{CellValue as GridCell, Column, ColumnKind, GridData, SqllyDataTable};
use sqlly_fabric::run_history::{RunOrigin, WorkspaceOutcome};
use sqlly_fabric::schedules::{ItemSchedule, NextRuns, next_runs};
use sqlly_fabric::{ListingFailure, run_history};

use super::run_view::{RunPeriod, RunScope, RunsView, schedule_words};
use super::*;

/// Next occurrences computed per schedule.
const NEXT_RUNS_SHOWN: usize = 3;
/// Items read at once in a runs or schedules load.
#[cfg(not(target_arch = "wasm32"))]
const LOAD_CONCURRENCY: usize = 4;

/// The Job type column's width for the labels on show: wide enough for the
/// longest (so "Notebook run (from pipeline)" is not cut), within bounds.
pub(super) fn job_type_width<'a>(labels: impl Iterator<Item = &'a str>) -> f32 {
    let longest = labels.map(|l| l.chars().count()).max().unwrap_or(0);
    // Roughly the UI font's average advance at the list's size.
    (longest as f32 * 7.2 + 8.0).clamp(96.0, 240.0)
}

fn failure_word(kind: ListingFailure) -> String {
    t(match kind {
        ListingFailure::NoAccess => "fabric_studio.history.reason_no_access",
        ListingFailure::SignInExpired => "fabric_studio.history.reason_sign_in",
        ListingFailure::NotFound => "fabric_studio.history.reason_not_found",
        ListingFailure::Throttled => "fabric_studio.history.reason_throttled",
        ListingFailure::Other => "fabric_studio.history.reason_other",
    })
}

fn local_wall_clock(t: Option<chrono::NaiveDateTime>) -> String {
    t.map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| super::t("fabric_studio.schedules.not_reported"))
}

impl FabricStudioView {
    /// View switch (Runs / Scheduled), workspace scope and, for runs, how
    /// far back the list reaches.
    pub(super) fn render_runs_controls(&self, cx: &mut Context<Self>) -> Div {
        let view = cx.entity().downgrade();
        let scope_view = view.clone();
        let period_view = view.clone();
        let rv = &self.state.run_view;
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(12.0))
            .px(s(16.0))
            .py(s(6.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(segmented_control(
                "fabric-runs-view",
                [
                    (RunsView::Runs, t("fabric_studio.history.view_runs")),
                    (
                        RunsView::Scheduled,
                        t("fabric_studio.history.view_scheduled"),
                    ),
                    (RunsView::Hotspots, t("fabric_studio.runs.view_hotspots")),
                ],
                rv.view,
                move |v, _w, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.state.run_view.view = v;
                        cx.notify();
                    });
                },
            ))
            .child(
                div()
                    .id("fabric-runs-scope-tip")
                    .tooltip(|window, cx| {
                        Tooltip::new(t("fabric_studio.history.scope_tooltip")).build(window, cx)
                    })
                    .child(segmented_control(
                        "fabric-runs-scope",
                        [
                            (
                                RunScope::Workspace,
                                t("fabric_studio.history.scope_workspace"),
                            ),
                            (RunScope::Prod, t("fabric_studio.history.scope_prod")),
                            (RunScope::All, t("fabric_studio.history.scope_all")),
                        ],
                        rv.scope,
                        move |v, _w, cx| {
                            let _ = scope_view.update(cx, |this, cx| {
                                this.state.run_view.scope = v;
                                cx.notify();
                            });
                        },
                    )),
            )
            .when(rv.view == RunsView::Runs, |d| {
                d.child(segmented_control(
                    "fabric-runs-period",
                    [
                        (RunPeriod::Day, t("fabric_studio.history.period_day")),
                        (RunPeriod::Week, t("fabric_studio.history.period_week")),
                        (RunPeriod::Month, t("fabric_studio.history.period_month")),
                        (RunPeriod::All, t("fabric_studio.history.period_all")),
                    ],
                    rv.period,
                    move |v, _w, cx| {
                        let _ = period_view.update(cx, |this, cx| {
                            this.state.run_view.period = v;
                            cx.notify();
                        });
                    },
                ))
            })
    }

    /// The Load button for the current view and scope, with the reason
    /// beside it when it cannot run.
    pub(super) fn render_scoped_load(&self, cx: &mut Context<Self>) -> Div {
        let schedules = self.state.run_view.view == RunsView::Scheduled;
        let block = if schedules {
            self.state.schedule_load_targets().err()
        } else {
            self.state.run_load_targets().err()
        };
        let loading = if schedules {
            self.state.run_view.schedules.is_loading()
        } else {
            self.state.runs.is_loading()
        };
        let button = if schedules {
            Button::new("fabric-schedules-load")
                .small()
                .label(t("fabric_studio.schedules.load"))
                .tooltip(t("fabric_studio.schedules.load_tooltip"))
                .on_click(cx.listener(|this, _, _, cx| this.load_schedules(cx)))
        } else {
            Button::new("fabric-runs-load")
                .small()
                .label(t("fabric_studio.runs.load"))
                .tooltip(t("fabric_studio.runs.load_tooltip"))
                .on_click(cx.listener(|this, _, _, cx| this.load_runs_scoped(cx)))
        };
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .when_some(block, |d, b| {
                d.child(disabled_reason(t(b.scope_block_key(schedules))))
            })
            .child(primary_button(button, loading || block.is_some()))
    }

    /// "Kept on this computer since …", how many runs only this computer
    /// has, and how many the period hides.
    pub(super) fn render_history_line(&self) -> Option<AnyElement> {
        let history = &self.state.run_view.history;
        let mut parts: Vec<String> = Vec::new();
        match history.since {
            Some(since) => parts.push(tf(
                "fabric_studio.history.kept_since",
                &[("date", &since.format("%Y-%m-%d").to_string())],
            )),
            None if matches!(self.state.mode, Mode::Live { .. }) => {
                parts.push(t("fabric_studio.history.kept_policy"))
            }
            None => return None,
        }
        // Counted once per change of the run list, not on every frame.
        let runs = self.runs_cache();
        let local = runs.local;
        if local > 0 {
            parts.push(tf(
                "fabric_studio.history.local_count",
                &[("count", &local.to_string())],
            ));
        }
        let outside = runs.outside_period;
        if outside > 0 {
            parts.push(tf(
                "fabric_studio.history.outside_period",
                &[("count", &outside.to_string())],
            ));
        }
        Some(
            div()
                .id("fabric-runs-history-line")
                .flex()
                .flex_row()
                .items_center()
                .gap(s(6.0))
                .px(s(16.0))
                .pt(s(8.0))
                .text_size(px(Theme::font_size_ratio(0.88)))
                .text_color(Theme::text_dim())
                .tooltip(|window, cx| {
                    Tooltip::new(t("fabric_studio.history.kept_tooltip")).build(window, cx)
                })
                .child(icon(AppIcon::History, Theme::text_dim()))
                .child(div().min_w_0().whitespace_normal().child(parts.join(" ")))
                .into_any_element(),
        )
    }

    /// One line per workspace that did not load cleanly, so failures are
    /// never silent gaps. `None` when every workspace loaded.
    pub(super) fn render_outcomes(&self, outcomes: &[WorkspaceOutcome]) -> Option<Div> {
        let shown: Vec<&WorkspaceOutcome> = outcomes
            .iter()
            .filter(|o| {
                !o.is_clean()
                    && self
                        .state
                        .scope_workspaces()
                        .is_none_or(|ids| ids.contains(&o.workspace_id))
            })
            .collect();
        if shown.is_empty() && self.state.run_view.capped.is_none() {
            return None;
        }
        let mut col = div()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .px(s(16.0))
            .pt(s(8.0))
            .text_size(px(Theme::font_size_ratio(0.88)));
        if let Some(total) = self.state.run_view.capped {
            col = col.child(div().text_color(Theme::text_dim()).child(tf(
                "fabric_studio.history.capped",
                &[
                    ("count", &run_view::LOAD_ITEM_LIMIT.to_string()),
                    ("total", &total.to_string()),
                ],
            )));
        }
        for (ix, o) in shown.into_iter().enumerate() {
            let mut sentences: Vec<String> = Vec::new();
            if o.not_listed {
                sentences.push(t("fabric_studio.history.outcome_not_listed"));
            }
            if let Some(first) = o.failed.first() {
                sentences.push(tf(
                    "fabric_studio.history.outcome_failed",
                    &[
                        ("count", &o.failed.len().to_string()),
                        ("items", &o.items.to_string()),
                        ("reason", &failure_word(first.kind)),
                    ],
                ));
            }
            if o.not_started > 0 {
                sentences.push(tf(
                    "fabric_studio.history.outcome_throttled",
                    &[("count", &o.not_started.to_string())],
                ));
            }
            if o.partial > 0 {
                sentences.push(tf(
                    "fabric_studio.history.outcome_partial",
                    &[("count", &o.partial.to_string())],
                ));
            }
            let tip: String = o
                .failed
                .iter()
                .map(|f| {
                    let name = self.item_name(&f.key);
                    format!("{name}: {}", f.message)
                })
                .collect::<Vec<_>>()
                .join("\n");
            let ws_name = self.state.run_workspace_name(&o.workspace_id);
            col = col.child(
                div()
                    .id(("fabric-runs-outcome", ix))
                    .flex()
                    .flex_row()
                    .items_start()
                    .gap(s(6.0))
                    .when(!tip.is_empty(), |d| {
                        d.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    })
                    .child(icon(AppIcon::Info, Theme::warning()))
                    .child(
                        div()
                            .flex_none()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(Theme::text())
                            .child(ws_name),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(sentences.join(" ")),
                    ),
            );
        }
        Some(col)
    }

    /// Duration column text; a run kept only locally whose last known
    /// status was still going says its duration is unknown rather than
    /// counting up.
    pub(super) fn run_duration_for(&self, run: &JobInstance, now: DateTime<Utc>) -> String {
        if !run.status.is_terminal() && self.state.run_origin(run) == RunOrigin::LocalHistory {
            return t("fabric_studio.runs.duration_unknown");
        }
        Self::run_duration_text(run, now)
    }

    /// The local-history mark in a run's Start cell.
    pub(super) fn local_history_mark(&self, run: &JobInstance, ix: usize) -> Option<AnyElement> {
        let last = utc(self.state.local_run_last_seen(run)?);
        let tip = tf("fabric_studio.history.local_tooltip", &[("date", &last)]);
        Some(
            div()
                .id(("fabric-run-local", ix))
                .flex_none()
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .child(icon(AppIcon::History, Theme::text_dim()))
                .into_any_element(),
        )
    }

    /// The "Source" row in a run's details.
    pub(super) fn run_source_row(&self, run: &JobInstance, cx: &mut Context<Self>) -> Div {
        let value = match (self.state.local_run_last_seen(run), self.state.is_sample()) {
            (Some(last_seen), _) => tf(
                "fabric_studio.history.source_local",
                &[("date", &utc(last_seen))],
            ),
            (None, true) => t("fabric_studio.sources.sample_data"),
            (None, false) => t("fabric_studio.sources.fabric_rest"),
        };
        self.fact_row(
            t("fabric_studio.history.source_label"),
            value,
            false,
            None,
            cx,
        )
    }

    // ---- Scheduled ---------------------------------------------------------------

    pub(super) fn render_scheduled(&self, cx: &mut Context<Self>) -> AnyElement {
        let live = matches!(self.state.mode, Mode::Live { .. });
        let has_schedules = self.state.run_view.schedules.ready().is_some();
        let header = self
            .section_header(Section::Runs, cx)
            .child(workspace_scope(&self.scheduled_workspaces()))
            .child(div().flex_1())
            .when(has_schedules, |d| {
                d.child(
                    Button::new("fabric-sched-copy-csv")
                        .small()
                        .outline()
                        .label(t("fabric_studio.history.copy_csv"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let (Some(inv), Some(sched)) = (
                                this.state.inventory.ready(),
                                this.state.run_view.schedules.ready(),
                            ) {
                                let csv = sqlly_fabric::surface_export::schedules_to_csv(
                                    &sched.schedules,
                                    inv,
                                );
                                this.copy(csv, "fabric_studio.notices.copied", cx);
                            }
                        })),
                )
                .child(
                    Button::new("fabric-sched-copy-json")
                        .small()
                        .outline()
                        .label(t("fabric_studio.history.copy_json"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let (Some(inv), Some(sched)) = (
                                this.state.inventory.ready(),
                                this.state.run_view.schedules.ready(),
                            ) {
                                let json = sqlly_fabric::surface_export::schedules_to_json(
                                    &sched.schedules,
                                    inv,
                                );
                                this.copy(json, "fabric_studio.notices.copied", cx);
                            }
                        })),
                )
            })
            .when(live, |d| d.child(self.render_scoped_load(cx)));
        let body: AnyElement = match &self.state.run_view.schedules {
            Load::NotLoaded => self.render_center_state(
                AppIcon::History,
                t("fabric_studio.schedules.not_loaded_title"),
                t("fabric_studio.schedules.not_loaded_body"),
                None,
            ),
            Load::Loading => self.render_center_state(
                AppIcon::Loading,
                match self.state.progress.schedules {
                    Some((done, total)) => tf(
                        "fabric_studio.schedules.loading_progress",
                        &[("done", &done.to_string()), ("total", &total.to_string())],
                    ),
                    None => t("fabric_studio.schedules.loading"),
                },
                String::new(),
                None,
            ),
            Load::Failed(f) => self.render_failure(f, RetryTarget::Schedules, cx),
            Load::Ready(set) => {
                let shown = self.state.scoped_schedules();
                let note = div()
                    .flex()
                    .flex_col()
                    .gap(s(2.0))
                    .px(s(16.0))
                    .pt(s(8.0))
                    .text_size(px(Theme::font_size_ratio(0.88)))
                    .text_color(Theme::text_dim())
                    .child(
                        div()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap(s(6.0))
                            .child(icon(AppIcon::Info, Theme::text_dim()))
                            .child(t("fabric_studio.schedules.computed_note")),
                    )
                    .child(tf(
                        "fabric_studio.schedules.read_at",
                        &[
                            ("time", &utc(set.read_at)),
                            ("items", &set.items.to_string()),
                        ],
                    ))
                    .child(t("fabric_studio.schedules.semantic_models_note"));
                let grid: AnyElement = if shown.is_empty() {
                    self.render_pane_empty(
                        t("fabric_studio.schedules.none_title"),
                        t("fabric_studio.schedules.none_body"),
                    )
                } else {
                    div()
                        .flex_1()
                        .min_h_0()
                        .mx(s(16.0))
                        .mt(s(10.0))
                        .children(self.schedule_grid(&shown, cx))
                        .into_any_element()
                };
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .child(note)
                    .when_some(self.render_outcomes(&set.outcomes), |d, o| d.child(o))
                    .child(grid)
                    .into_any_element()
            }
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(self.render_runs_controls(cx))
            .child(div().flex_1().min_h_0().flex().flex_col().child(body))
            .into_any_element()
    }

    /// Workspaces the Scheduled view shows: those in scope.
    fn scheduled_workspaces(&self) -> Vec<&Workspace> {
        let Some(inv) = self.state.inventory.ready() else {
            return Vec::new();
        };
        match self.state.scope_workspaces() {
            Some(ids) => inv
                .workspaces
                .iter()
                .filter(|w| ids.contains(&w.id))
                .collect(),
            None => inv.workspaces.iter().collect(),
        }
    }

    /// One row of cells per schedule.
    fn schedule_rows(&self, shown: &[&ItemSchedule]) -> Vec<[String; 8]> {
        let now = Utc::now();
        shown
            .iter()
            .map(|s| {
                let ws = self
                    .state
                    .inventory
                    .ready()
                    .and_then(|inv| inv.workspace(&s.item.workspace_id))
                    .map(workspace_title)
                    .unwrap_or_else(|| self.state.run_workspace_name(&s.item.workspace_id));
                let next = match next_runs(s, now, NEXT_RUNS_SHOWN) {
                    NextRuns::At(times) => times
                        .iter()
                        .map(|t| utc_short(*t))
                        .collect::<Vec<_>>()
                        .join(", "),
                    NextRuns::Disabled => t("fabric_studio.schedules.next_disabled"),
                    NextRuns::Ended => t("fabric_studio.schedules.next_ended"),
                    NextRuns::UnknownTimeZone(zone) => tf(
                        "fabric_studio.schedules.next_unknown_zone",
                        &[("zone", zone.as_str())],
                    ),
                    NextRuns::NotComputed => t("fabric_studio.schedules.next_not_computed"),
                };
                [
                    self.item_name(&s.item),
                    ws,
                    job_type_label(&s.job_type),
                    t(if s.enabled {
                        "fabric_studio.schedules.enabled"
                    } else {
                        "fabric_studio.schedules.disabled"
                    }),
                    schedule_words(&s.config),
                    s.time_zone
                        .clone()
                        .unwrap_or_else(|| t("fabric_studio.schedules.not_reported")),
                    tf(
                        "fabric_studio.schedules.window",
                        &[
                            ("start", &local_wall_clock(s.start)),
                            ("end", &local_wall_clock(s.end)),
                        ],
                    ),
                    next,
                ]
            })
            .collect()
    }

    /// The schedules grid, rebuilt only when its text changes (new data,
    /// scope, language, or the minute the next runs roll over).
    fn schedule_grid(
        &self,
        shown: &[&ItemSchedule],
        cx: &mut Context<Self>,
    ) -> Option<Entity<SqllyDataTable>> {
        let rows = self.schedule_rows(shown);
        let headers = [
            ("fabric_studio.schedules.col_item", 180.0),
            ("fabric_studio.schedules.col_workspace", 200.0),
            ("fabric_studio.schedules.col_job_type", 150.0),
            ("fabric_studio.schedules.col_state", 90.0),
            ("fabric_studio.schedules.col_schedule", 260.0),
            ("fabric_studio.schedules.col_time_zone", 190.0),
            ("fabric_studio.schedules.col_window", 280.0),
            ("fabric_studio.schedules.col_next_runs", 380.0),
        ];
        let titles: Vec<String> = headers.iter().map(|(k, _)| t(k)).collect();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        titles.hash(&mut hasher);
        rows.hash(&mut hasher);
        let sig = hasher.finish();
        self.schedule_grid.get_or_build(sig, || {
            let columns = titles
                .into_iter()
                .zip(headers.iter())
                .map(|(title, (_, w))| Column::new(title, ColumnKind::Text, *w))
                .collect();
            let cells = rows
                .into_iter()
                .map(|r| r.into_iter().map(GridCell::Text).collect())
                .collect();
            let data = GridData::new(columns, cells).unwrap_or_else(|_| {
                GridData::new(Vec::new(), Vec::new()).expect("an empty grid is valid")
            });
            let view = SqllyDataTable::builder(data)
                .config(Default::default())
                .context_menu_visibility(crate::grid_bridge::grid_menu_tooltip_policy)
                .theme(crate::grid_bridge::build_grid_theme())
                .build(cx);
            Some(cx.new(|_| view))
        })
    }

    // ---- loads (native only) -------------------------------------------------------

    /// Runs for every job-capable item in the scope, a few at a time with
    /// an "n of m" count. Merged into this account's kept history, which is
    /// saved; a run Fabric no longer lists is kept, never deleted.
    pub(super) fn load_runs_scoped(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Ok(targets) = self.state.run_load_targets() else {
                return;
            };
            let Some(inv) = self.state.inventory.ready() else {
                return;
            };
            let items: Vec<Item> = inv.items.clone();
            self.state.set_runs(Load::Loading);
            self.state.progress.runs = Some((0, targets.keys.len()));
            cx.notify();
            let keys = targets.keys.clone();
            self.with_token(
                super::Op::Runs,
                cx,
                async move |live, progress| {
                    let client = live.client();
                    let waits = client.throttle_waits();
                    let out = run_history::sweep(
                        &keys,
                        LOAD_CONCURRENCY,
                        run_history::THROTTLE_RETRIES,
                        &live.sleeper,
                        waits,
                        |k: ResourceKey| {
                            let client = &client;
                            async move { client.list_job_instances(&k).await }
                        },
                        |done, total| progress.set(done, total),
                    )
                    .await;
                    let mut runs = Vec::new();
                    let mut complete = Vec::new();
                    for (key, result) in &out.done {
                        if let Ok(listing) = result {
                            runs.extend(listing.items.iter().cloned());
                            if listing.complete {
                                complete.push(key.clone());
                            }
                        }
                    }
                    let outcomes = run_history::outcomes_by_workspace(
                        &targets.workspaces,
                        &out.done,
                        |l| l.complete,
                        &out.not_started,
                        &targets.not_listed,
                    );
                    let observed = observed_lineage(&client, &items, &runs).await;
                    Ok::<_, ApiError>((runs, complete, outcomes, observed, targets.capped))
                },
                |this, result, cx| match result {
                    Ok(Ok((runs, complete, outcomes, observed, capped))) => {
                        this.merge_observed(observed);
                        this.rebuild_live_lineage(cx);
                        let now = Utc::now();
                        let mut history = std::mem::take(&mut this.state.run_view.history);
                        let inv = this.state.inventory.ready();
                        history.merge(
                            &runs,
                            &complete,
                            |k| {
                                (
                                    inv.and_then(|i| i.item(k)).map(|i| i.display_name.clone()),
                                    inv.and_then(|i| i.workspace(&k.workspace_id))
                                        .map(|w| w.display_name.clone()),
                                )
                            },
                            now,
                        );
                        history.prune(now, run_history::KEEP_DAYS, run_history::KEEP_PER_ITEM);
                        this.state.show_history(history, now);
                        if this.state.runs.ready().is_none() {
                            this.state.set_runs(Load::Ready(Vec::new()));
                        }
                        this.state.run_view.outcomes = Some(outcomes);
                        this.state.run_view.capped = capped;
                        this.save_run_history(cx);
                    }
                    Ok(Err(e)) => this.state.set_runs(Load::Failed(Failure::Api(e))),
                    Err(f) => this.state.set_runs(Load::Failed(f)),
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// Writes the signed-in account's run history in the background. A
    /// failed write only loses history, so it is logged, not shown.
    #[cfg(not(target_arch = "wasm32"))]
    fn save_run_history(&self, cx: &mut Context<Self>) {
        let Some((binding, _)) = self.live_binding() else {
            return;
        };
        // No data folder on this computer: nothing is kept.
        let Some(dir) = run_store::default_dir() else {
            return;
        };
        let history = self.state.run_view.history.clone();
        cx.background_spawn(async move {
            if let Err(e) = run_store::save(&dir, &binding.account_id, &history, Utc::now()) {
                tracing::warn!("could not save Fabric run history: {e}");
            }
        })
        .detach();
    }

    /// Schedules of every schedulable item in the scope, a few at a time.
    /// A job type Fabric says an item does not support counts as no
    /// schedule, not as a failure.
    pub(super) fn load_schedules(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let Ok(targets) = self.state.schedule_load_targets() else {
                return;
            };
            self.state.run_view.schedules = Load::Loading;
            self.state.progress.schedules = Some((0, targets.keys.len()));
            cx.notify();
            self.with_token(
                super::Op::Schedules,
                cx,
                async move |live, progress| {
                    let client = live.client();
                    let waits = client.throttle_waits();
                    let out = run_history::sweep(
                        &targets.keys,
                        LOAD_CONCURRENCY,
                        run_history::THROTTLE_RETRIES,
                        &live.sleeper,
                        waits,
                        |(k, jt): (ResourceKey, String)| {
                            let client = &client;
                            async move {
                                match client.list_item_schedules(&k, &jt).await {
                                    Err(ApiError::Unsupported { .. }) => {
                                        Ok(sqlly_fabric::rest::Listing {
                                            items: Vec::new(),
                                            complete: true,
                                        })
                                    }
                                    other => other,
                                }
                            }
                        },
                        |done, total| progress.set(done, total),
                    )
                    .await;
                    let mut schedules = Vec::new();
                    let done: Vec<(ResourceKey, Result<bool, ApiError>)> = out
                        .done
                        .into_iter()
                        .map(|((k, _), r)| {
                            (
                                k,
                                r.map(|l| {
                                    schedules.extend(l.items);
                                    l.complete
                                }),
                            )
                        })
                        .collect();
                    let not_started: Vec<ResourceKey> =
                        out.not_started.into_iter().map(|(k, _)| k).collect();
                    let outcomes = run_history::outcomes_by_workspace(
                        &targets.workspaces,
                        &done,
                        |c| *c,
                        &not_started,
                        &targets.not_listed,
                    );
                    let mut items: Vec<&ResourceKey> =
                        targets.keys.iter().map(|(k, _)| k).collect();
                    items.dedup();
                    Ok::<_, ApiError>(run_view::ScheduleSet {
                        items: items.len(),
                        schedules,
                        outcomes,
                        read_at: Utc::now(),
                    })
                },
                |this, result, _cx| {
                    this.state.run_view.schedules = match result {
                        Ok(Ok(set)) => Load::Ready(set),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }
}

/// What decides which runs Job runs shows.
#[derive(Clone, PartialEq)]
struct RunsKey {
    generation: u64,
    runs_rev: u64,
    inv_rev: u64,
    scope: Option<BTreeSet<String>>,
    period: run_view::RunPeriod,
    as_of: Option<DateTime<Utc>>,
    filter: RunFilter,
    item: Option<ResourceKey>,
}

/// The runs Job runs shows and what is derived from them.
pub(super) struct RunsCache {
    key: RunsKey,
    /// Changes when the runs on show do; not when the cache only aged.
    pub(super) serial: u64,
    built_at: DateTime<Utc>,
    /// Every run in the scope and period, newest first: the timeline's axis.
    all: Vec<JobInstance>,
    /// Positions in `all` of the runs that pass the status and item filters:
    /// the list's rows.
    visible: Vec<usize>,
    visible_ids: BTreeSet<String>,
    timeline: Option<Timeline>,
    /// Width of the Job type column, in unscaled pixels.
    job_width: f32,
    /// Items with runs in the scope and period, for the item filter.
    pub(super) items: Vec<ResourceKey>,
    /// Whether a run is still going, so its bar and duration keep growing.
    live: bool,
    /// Runs in `all` that only this computer still has.
    local: usize,
    /// Runs in the scope that the period hides.
    outside_period: usize,
}

impl RunsCache {
    /// How long running bars may lag before the cache is built again.
    const REFRESH_SECS: i64 = 30;

    fn build(state: &StudioState, key: RunsKey, serial: u64, now: DateTime<Utc>) -> Self {
        let all: Vec<JobInstance> = state.scoped_runs().into_iter().cloned().collect();
        let visible: Vec<usize> = all
            .iter()
            .enumerate()
            .filter(|(_, r)| state::run_passes(r, key.filter, key.item.as_ref()))
            .map(|(ix, _)| ix)
            .collect();
        let visible_ids: BTreeSet<String> = visible.iter().map(|&ix| all[ix].id.clone()).collect();
        let timeline = timeline(&all, now, TIMELINE_ITEM_LANES).map(|mut tl| {
            tl.retain_runs(|i| visible_ids.contains(&all[i].id));
            tl
        });
        let labels: BTreeSet<String> = visible
            .iter()
            .map(|&ix| job_type_label(&all[ix].job_type))
            .collect();
        let job_width = runs_ui::job_type_width(labels.iter().map(String::as_str));
        let live = all.iter().any(|r| !r.status.is_terminal());
        let local = all
            .iter()
            .filter(|r| state.run_origin(r) == sqlly_fabric::run_history::RunOrigin::LocalHistory)
            .count();
        Self {
            local,
            outside_period: state.runs_outside_period(),
            key,
            serial,
            built_at: now,
            visible,
            visible_ids,
            timeline,
            job_width,
            items: state.run_items(),
            live,
            all,
        }
    }

    fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.live && (now - self.built_at).num_seconds() >= Self::REFRESH_SECS
    }

    /// The run in list row `pos`.
    fn run(&self, pos: usize) -> Option<&JobInstance> {
        self.all.get(*self.visible.get(pos)?)
    }

    /// The list row of the run with `id`.
    fn position(&self, id: &str) -> Option<usize> {
        if !self.visible_ids.contains(id) {
            return None;
        }
        self.visible.iter().position(|&ix| self.all[ix].id == id)
    }
}

/// Column choices of the Job runs list that depend on the window and the
/// runs on show.
#[derive(Clone, Copy)]
struct RunCols {
    show_env: bool,
    show_job: bool,
    job_w: gpui::Pixels,
}

impl RunCols {
    /// Status, Environment, Start, Duration and the least Failure reason.
    fn fixed_widths() -> (
        gpui::Pixels,
        gpui::Pixels,
        gpui::Pixels,
        gpui::Pixels,
        gpui::Pixels,
    ) {
        (s(132.0), s(64.0), s(150.0), s(96.0), s(140.0))
    }
}

fn run_item_cell(d: Div) -> Div {
    d.flex_1()
        .min_w(s(110.0))
        .max_w(s(280.0))
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
}

fn run_fixed_cell(d: Div, w: gpui::Pixels) -> Div {
    d.w(w)
        .flex_none()
        .overflow_hidden()
        .text_ellipsis()
        .whitespace_nowrap()
}

/// Content width from which the Job runs table has room for Job type.
pub(super) const RUNS_JOB_TYPE_WIDTH: f32 = 1000.0;

/// Most items the run timeline gives a lane of their own.
const TIMELINE_ITEM_LANES: usize = 3;

/// A UTC time under a column header that already says UTC.
fn utc_short(ts: DateTime<Utc>) -> String {
    ts.format("%Y-%m-%d %H:%M").to_string()
}

/// The hour and minute of a tick on the run timeline's UTC axis.
fn utc_clock(ts: DateTime<Utc>) -> String {
    ts.format("%H:%M").to_string()
}

fn job_type_label(job_type: &str) -> String {
    match state::job_type_key(job_type) {
        Some(key) => t(key),
        None => job_type.to_string(),
    }
}

/// Timeline bar colour: succeeded runs in neutral ink, colour only for
/// failed and running or queued runs.
fn bar_color(s: &JobStatus) -> Hsla {
    match BarTone::for_status(s) {
        BarTone::Neutral => Theme::text_dim(),
        BarTone::Failed => Theme::error(),
        BarTone::Active => Theme::info(),
    }
}

pub(super) fn status_label(s: &JobStatus) -> String {
    match s {
        JobStatus::NotStarted => t("fabric_studio.runs.status_not_started"),
        JobStatus::InProgress => t("fabric_studio.runs.status_in_progress"),
        JobStatus::Completed => t("fabric_studio.runs.status_completed"),
        JobStatus::Failed => t("fabric_studio.runs.status_failed"),
        JobStatus::Cancelled => t("fabric_studio.runs.status_cancelled"),
        JobStatus::Deduped => t("fabric_studio.runs.status_deduped"),
        // Fabric's own word for it is in the tooltip and the run details.
        JobStatus::Unknown(_) => t("fabric_studio.runs.status_unrecognized"),
    }
}

/// A run's status mark in the list, by shape as well as colour: a filled
/// dot for succeeded, a crossed circle for failed, a partial ring for
/// running, an empty ring for queued and a neutral dash for cancelled,
/// skipped or unrecognised. The failure mark is the largest, so success
/// never out-shouts it. On a selected row every mark takes the row ink
/// (`Theme::selection_fg`): only full ink is readable on the selection fill.
pub(super) fn status_glyph(status: &JobStatus, selected: bool) -> Div {
    let ink = |c: Hsla| Theme::selection_fg(selected, c);
    let size = px(Theme::inline_icon_size());
    let frame = div()
        .flex_none()
        .size(size)
        .flex()
        .items_center()
        .justify_center();
    match StatusShape::for_status(status) {
        StatusShape::Dot => {
            frame.child(div().size(s(6.0)).rounded_full().bg(ink(Theme::success())))
        }
        StatusShape::Cross => frame.child(
            Icon::new(IconName::CircleX)
                .size(size)
                .text_color(ink(Theme::error())),
        ),
        StatusShape::Spinner => frame.child(
            Icon::new(IconName::LoaderCircle)
                .size(size)
                .text_color(ink(Theme::info())),
        ),
        StatusShape::Ring => frame.child(
            div()
                .size(s(8.0))
                .rounded_full()
                .border_2()
                .border_color(ink(Theme::info())),
        ),
        StatusShape::Dash => frame.child(
            div()
                .w(s(8.0))
                .h(s(2.0))
                .rounded(px(1.0))
                .bg(ink(Theme::text_dim())),
        ),
    }
}

/// One line under the run timeline naming each mark, with a small sample
/// of it, in dim text. Quiet stretches and overlap counts are listed only
/// when the strip shows them.
fn run_timeline_legend(quiet: bool, overlap: bool, indent: Option<f32>) -> Div {
    let bar = |d: Div| d.flex_none().w(s(14.0)).h(s(6.0)).rounded(s(2.0));
    let entry = |swatch: Div, key: &str| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(5.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .h(s(12.0))
                    .child(swatch),
            )
            .child(t(key))
    };
    let ended = |color: Hsla, end: Div| {
        div()
            .flex()
            .flex_row()
            .items_center()
            .child(bar(div()).bg(color).rounded_r(px(0.0)))
            .child(end)
    };
    div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .gap_x(s(14.0))
        .gap_y(s(2.0))
        .mt(s(4.0))
        .when_some(indent, |d, w| d.pl(s(w)))
        .text_size(px(Theme::font_size_ratio(0.85)))
        .text_color(Theme::text_dim())
        .child(entry(
            bar(div()).bg(Theme::text_dim()),
            "fabric_studio.runs.legend_succeeded",
        ))
        .child(entry(
            ended(
                Theme::error(),
                div().w(s(2.0)).h(s(10.0)).bg(Theme::error()),
            ),
            "fabric_studio.runs.legend_failed",
        ))
        .child(entry(
            ended(
                Theme::info(),
                div().w(px(1.0)).h(s(12.0)).bg(Theme::text_dim()),
            ),
            "fabric_studio.runs.legend_running",
        ))
        .child(entry(
            div()
                .size(s(8.0))
                .rounded_full()
                .border_2()
                .border_color(Theme::info()),
            "fabric_studio.runs.legend_queued",
        ))
        .child(entry(
            bar(div()).border_1().border_color(Theme::text_dim()),
            "fabric_studio.runs.legend_other",
        ))
        .when(quiet, |d| {
            d.child(entry(
                div().w(s(14.0)).h(s(12.0)).bg(Theme::row_hover()),
                "fabric_studio.runs.legend_quiet",
            ))
        })
        .when(overlap, |d| {
            d.child(entry(
                div()
                    .h(s(12.0))
                    .px(s(3.0))
                    .flex()
                    .items_center()
                    .rounded(s(3.0))
                    .border_1()
                    .border_color(Theme::text_dim())
                    .text_size(px(Theme::font_size_ratio(0.75)))
                    .child("2"),
                "fabric_studio.runs.legend_overlap",
            ))
        })
}

impl FabricStudioView {
    fn render_hotspots(&self, cx: &mut Context<Self>) -> AnyElement {
        let now = Utc::now();
        let Some(inv) = self.state.inventory.ready() else {
            return self.render_not_loaded(cx);
        };
        let schedules: &[sqlly_fabric::schedules::ItemSchedule] = self
            .state
            .run_view
            .schedules
            .ready()
            .map(|s| s.schedules.as_slice())
            .unwrap_or(&[]);
        let mut tables = Vec::new();
        for read in self.state.health.reads.values() {
            if let Some(h) = read.ready() {
                tables.extend(h.tables.iter().cloned());
            }
        }
        let report =
            sqlly_fabric::hotspots::analyze_hotspots(sqlly_fabric::hotspots::HotspotInput {
                inventory: inv,
                capacities: &[],
                runs: &self.state.run_view.history.runs,
                schedules,
                table_health: &tables,
                now,
            });
        let md_text = sqlly_fabric::hotspots::hotspots_to_markdown(&report);
        let json_text = sqlly_fabric::hotspots::hotspots_to_json(&report).unwrap_or_default();
        let header = self
            .section_header(Section::Runs, cx)
            .child(div().flex_1())
            .child(
                Button::new("fabric-hotspots-copy-md")
                    .small()
                    .outline()
                    .label(t("fabric_studio.runs.copy_hotspots_md"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(md_text.clone(), "fabric_studio.notices.copied", cx);
                    })),
            )
            .child(
                Button::new("fabric-hotspots-copy-json")
                    .small()
                    .outline()
                    .label(t("fabric_studio.runs.copy_hotspots_json"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.copy(json_text.clone(), "fabric_studio.notices.copied", cx);
                    })),
            );
        let bar = self.render_runs_controls(cx);
        let mut body = div()
            .id("fabric-hotspots-body")
            .flex_1()
            .overflow_y_scroll()
            .p(s(16.0))
            .flex()
            .flex_col()
            .gap(s(10.0))
            .child(
                div()
                    .text_size(px(Theme::font_size_ratio(1.0)))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(Theme::text())
                    .child(t("fabric_studio.runs.hotspots_heading")),
            );
        if report.findings.is_empty() {
            body = body.child(
                div()
                    .text_size(px(Theme::font_size_ratio(0.92)))
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.runs.hotspots_clean")),
            );
        } else {
            for (i, f) in report.findings.iter().enumerate() {
                let tone = match f.severity {
                    sqlly_fabric::hotspots::HotspotSeverity::Critical => Theme::error(),
                    sqlly_fabric::hotspots::HotspotSeverity::Warning => Theme::warning(),
                    sqlly_fabric::hotspots::HotspotSeverity::Info => Theme::text_dim(),
                };
                body = body.child(
                    div()
                        .id(("fabric-hotspot-row", i))
                        .p(s(10.0))
                        .rounded(px(6.0))
                        .border_1()
                        .border_color(Theme::border())
                        .flex()
                        .flex_col()
                        .gap(s(4.0))
                        .child(
                            div()
                                .flex()
                                .flex_row()
                                .items_center()
                                .gap(s(8.0))
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.82)))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(tone)
                                        .child(f.severity.label()),
                                )
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.82)))
                                        .text_color(Theme::text_dim())
                                        .child(f.kind.label()),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(Theme::font_size_ratio(0.94)))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(Theme::text())
                                        .child(f.title.clone()),
                                )
                                .child(
                                    div()
                                        .text_size(px(Theme::font_size_ratio(0.84)))
                                        .text_color(Theme::text_dim())
                                        .child(f.metric.clone()),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.86)))
                                .text_color(Theme::text_dim())
                                .child(f.detail.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(Theme::font_size_ratio(0.84)))
                                .text_color(Theme::text())
                                .child(f.remediation.clone()),
                        ),
                );
            }
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(bar)
            .child(body)
            .into_any_element()
    }

    pub(super) fn render_runs(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.state.mode, Mode::Idle) {
            return self.render_not_loaded(cx);
        }
        if self.state.run_view.view == run_view::RunsView::Scheduled {
            return self.render_scheduled(cx);
        }
        if self.state.run_view.view == run_view::RunsView::Hotspots {
            return self.render_hotspots(cx);
        }
        let live = matches!(self.state.mode, Mode::Live { .. });
        let view = cx.entity().downgrade();
        let mut header = self
            .section_header(Section::Runs, cx)
            .child(workspace_scope(&self.state.runs_workspaces()))
            .child(
                // "Active" needs one sentence: it covers queued and
                // unrecognised runs too, not only running ones.
                div()
                    .id("fabric-run-filter-tip")
                    .tooltip(|window, cx| {
                        Tooltip::new(t("fabric_studio.runs.filter_tooltip")).build(window, cx)
                    })
                    .child(segmented_control(
                        "fabric-run-filter",
                        [
                            (RunFilter::All, t("fabric_studio.runs.filter_all")),
                            (RunFilter::Failed, t("fabric_studio.runs.filter_failed")),
                            (RunFilter::Active, t("fabric_studio.runs.filter_active")),
                        ],
                        self.state.run_filter,
                        move |f, _w, cx| {
                            let _ = view.update(cx, |this, cx| {
                                this.state.run_filter = f;
                                cx.notify();
                            });
                        },
                    )),
            )
            .when(
                self.state.runs.ready().is_some_and(|r| !r.is_empty()),
                |d| {
                    d.child(
                        div().w(s(240.0)).child(
                            Select::new(&self.run_item_picker)
                                .small()
                                .search_placeholder(item_search_placeholder()),
                        ),
                    )
                },
            )
            .child(div().flex_1());
        if self.state.runs.ready().is_some() {
            header = header
                .child(
                    Button::new("fabric-runs-copy-csv")
                        .small()
                        .outline()
                        .label(t("fabric_studio.history.copy_csv"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let now = Utc::now();
                            let inv = this.state.inventory.ready();
                            let rows: Vec<sqlly_fabric::run_history::StoredRun> = this
                                .state
                                .visible_runs()
                                .into_iter()
                                .map(|j| sqlly_fabric::run_history::StoredRun {
                                    id: j.id.clone(),
                                    item: j.item.clone(),
                                    item_name: inv.and_then(|i| {
                                        i.item(&j.item).map(|it| it.display_name.clone())
                                    }),
                                    workspace_name: inv.and_then(|i| {
                                        i.workspace(&j.item.workspace_id)
                                            .map(|w| w.display_name.clone())
                                    }),
                                    job_type: j.job_type.clone(),
                                    invoke_type: j.invoke_type.clone(),
                                    status: j.status.api_name().to_string(),
                                    failure_code: j.failure_code.clone(),
                                    failure_message: j.failure_message.clone(),
                                    root_activity_id: j.root_activity_id.clone(),
                                    start: j.start,
                                    end: j.end,
                                    first_seen: now,
                                    last_seen: now,
                                })
                                .collect();
                            let csv = sqlly_fabric::surface_export::runs_to_csv(&rows);
                            this.copy(csv, "fabric_studio.notices.copied", cx);
                        })),
                )
                .child(
                    Button::new("fabric-runs-copy-json")
                        .small()
                        .outline()
                        .label(t("fabric_studio.history.copy_json"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let now = Utc::now();
                            let inv = this.state.inventory.ready();
                            let rows: Vec<sqlly_fabric::run_history::StoredRun> = this
                                .state
                                .visible_runs()
                                .into_iter()
                                .map(|j| sqlly_fabric::run_history::StoredRun {
                                    id: j.id.clone(),
                                    item: j.item.clone(),
                                    item_name: inv.and_then(|i| {
                                        i.item(&j.item).map(|it| it.display_name.clone())
                                    }),
                                    workspace_name: inv.and_then(|i| {
                                        i.workspace(&j.item.workspace_id)
                                            .map(|w| w.display_name.clone())
                                    }),
                                    job_type: j.job_type.clone(),
                                    invoke_type: j.invoke_type.clone(),
                                    status: j.status.api_name().to_string(),
                                    failure_code: j.failure_code.clone(),
                                    failure_message: j.failure_message.clone(),
                                    root_activity_id: j.root_activity_id.clone(),
                                    start: j.start,
                                    end: j.end,
                                    first_seen: now,
                                    last_seen: now,
                                })
                                .collect();
                            let json = sqlly_fabric::surface_export::runs_to_json(&rows);
                            this.copy(json, "fabric_studio.notices.copied", cx);
                        })),
                );
        }
        if live {
            header = header.child(self.render_scoped_load(cx));
        }
        let body: AnyElement = match &self.state.runs {
            Load::NotLoaded => self.render_center_state(
                AppIcon::Play,
                t("fabric_studio.runs.not_loaded_title"),
                t("fabric_studio.runs.not_loaded_body"),
                None,
            ),
            Load::Loading => self.render_center_state(
                AppIcon::Loading,
                match self.state.progress.runs {
                    Some((done, total)) => tf(
                        "fabric_studio.history.loading_progress",
                        &[("done", &done.to_string()), ("total", &total.to_string())],
                    ),
                    None => t("fabric_studio.runs.loading"),
                },
                String::new(),
                None,
            ),
            Load::Failed(f) => self.render_failure(f, RetryTarget::Runs, cx),
            Load::Ready(_) => self.render_run_list(cx),
        };
        let outcomes = self
            .state
            .run_view
            .outcomes
            .as_ref()
            .filter(|_| !self.state.runs.is_loading())
            .and_then(|o| self.render_outcomes(o));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(self.render_runs_controls(cx))
            .when_some(self.render_history_line(), |d, l| d.child(l))
            .when_some(outcomes, |d, o| d.child(o))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// Duration column text: a finished run's length, a running run's
    /// elapsed time (its status already says Running), or why there is none.
    fn run_duration_text(run: &JobInstance, now: DateTime<Utc>) -> String {
        match run_duration(run, now) {
            RunDuration::Took(d) => d,
            RunDuration::Running(Some(elapsed)) => elapsed,
            RunDuration::Running(None) => t("fabric_studio.runs.running"),
            RunDuration::NotStarted => t("fabric_studio.runs.not_started"),
            RunDuration::Unknown => t("fabric_studio.runs.duration_unknown"),
            RunDuration::NotReported => t("fabric_studio.runs.not_reported"),
        }
    }

    /// Keeps the Job runs cursor row in view. Rows are the scroll list's
    /// children, with the open run's detail right under its row.
    pub(super) fn scroll_runs_to_cursor(&self) {
        let runs = self.runs_cache();
        let Some(id) = self
            .state
            .run_cursor
            .as_deref()
            .or(self.state.selected_run.as_deref())
        else {
            return;
        };
        let Some(ix) = runs.position(id) else {
            return;
        };
        let open = self
            .state
            .selected_run
            .as_deref()
            .and_then(|o| runs.position(o));
        self.sync_runs_list(&runs, open);
        let open_above = open.is_some_and(|open| open < ix);
        self.runs_list
            .scroll_to_reveal_item(ix + usize::from(open_above));
    }

    /// The runs on show, worked out once per change of the run list, scope,
    /// period or filters rather than on every frame.
    pub(super) fn runs_cache(&self) -> Rc<RunsCache> {
        let key = RunsKey {
            generation: self.generation,
            runs_rev: self.state.runs_rev,
            inv_rev: self.state.inv_rev,
            scope: self.state.scope_workspaces(),
            period: self.state.run_view.period,
            as_of: self.state.run_view.as_of,
            filter: self.state.run_filter,
            item: self.state.run_item.clone(),
        };
        let now = Utc::now();
        let held = self.runs_cache.borrow().clone();
        let same = held.as_ref().is_some_and(|c| c.key == key);
        if let Some(cache) = &held
            && same
            && !cache.is_stale(now)
        {
            return cache.clone();
        }
        // A cache that only aged (running bars grow) keeps its serial, so
        // the list keeps its scroll position and the item filter its text.
        let serial = match &held {
            Some(cache) if same => cache.serial,
            _ => {
                self.runs_serial.set(self.runs_serial.get() + 1);
                self.runs_serial.get()
            }
        };
        let cache = Rc::new(RunsCache::build(&self.state, key, serial, now));
        *self.runs_cache.borrow_mut() = Some(cache.clone());
        cache
    }

    /// Brings the virtual list in step with the rows it shows: a new set of
    /// runs starts over; opening or closing a run's details only adds or
    /// removes that one row, so the scroll position stays.
    fn sync_runs_list(&self, runs: &RunsCache, open: Option<usize>) {
        let now = (runs.serial, open);
        match self.runs_list_sig.get() {
            Some(was) if was == now => {}
            Some((serial, was_open)) if serial == runs.serial => {
                if let Some(p) = was_open {
                    self.runs_list.splice(p + 1..p + 2, 0);
                }
                if let Some(p) = open {
                    self.runs_list.splice(p + 1..p + 1, 1);
                }
            }
            _ => self
                .runs_list
                .reset(runs.visible.len() + usize::from(open.is_some())),
        }
        self.runs_list_sig.set(Some(now));
    }

    fn render_run_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let runs = self.runs_cache();
        if runs.visible.is_empty() {
            return self.render_pane_empty(
                t("fabric_studio.runs.none_title"),
                t("fabric_studio.runs.none_body"),
            );
        }
        let now = Utc::now();
        // The timeline's axis spans every run in the scope and period, so
        // filtering leaves the runs it hides out of the strip without
        // rescaling it.
        let strip = runs.timeline.as_ref().map(|tl| {
            self.render_run_timeline(tl, &runs.all, &runs.visible_ids, runs.built_at, cx)
        });

        // Column budget: Status, Item (capped) and Failure reason (the
        // remainder) always fit; Job type drops out on narrow windows and
        // Invoked lives in the run details.
        let cols = RunCols {
            show_env: self.state.runs_environment_column(),
            show_job: self.content_width.get() >= Theme::scaled(RUNS_JOB_TYPE_WIDTH),
            job_w: s(runs.job_width),
        };
        let RunCols {
            show_env,
            show_job,
            job_w,
        } = cols;
        let (status_w, env_w, start_w, duration_w, reason_min) = RunCols::fixed_widths();
        let (item_cell, fixed) = (run_item_cell, run_fixed_cell);
        let head = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(12.0))
            .h(px(Theme::row_height()))
            .px(s(16.0))
            .mt(s(10.0))
            .border_t_1()
            .border_b_1()
            .border_color(Theme::border())
            .text_size(px(Theme::font_size_ratio(0.88)))
            .text_color(Theme::text_dim())
            .child(fixed(div(), status_w).child(t("fabric_studio.runs.col_status")))
            .child(item_cell(div()).child(t("fabric_studio.runs.col_item")))
            .when(show_env, |d| {
                d.child(fixed(div(), env_w).child(t("fabric_studio.runs.col_environment")))
            })
            .when(show_job, |d| {
                d.child(fixed(div(), job_w).child(t("fabric_studio.runs.col_job_type")))
            })
            .child(fixed(div(), start_w).child(t("fabric_studio.runs.col_start")))
            .child(
                fixed(div(), duration_w)
                    .text_right()
                    .child(t("fabric_studio.runs.col_duration")),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(reason_min)
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(t("fabric_studio.runs.col_failure_reason")),
            );

        let open = self
            .state
            .selected_run
            .as_deref()
            .and_then(|id| runs.position(id));
        self.sync_runs_list(&runs, open);
        let rows = runs.clone();
        let list = div().flex_1().min_h_0().child(
            gpui::list(
                self.runs_list.clone(),
                cx.processor(move |this, ix: usize, _window, cx| {
                    // The open run's details are the row right under it.
                    let (pos, detail) = match open {
                        Some(p) if ix == p + 1 => (p, true),
                        Some(p) if ix > p + 1 => (ix - 1, false),
                        _ => (ix, false),
                    };
                    match rows.run(pos) {
                        Some(run) if detail => this
                            .render_run_detail(run, cols.show_job, now, cx)
                            .into_any_element(),
                        Some(run) => this.render_run_row(run, pos, cols, now, cx),
                        None => div().into_any_element(),
                    }
                }),
            )
            .size_full(),
        );
        div()
            .size_full()
            .flex()
            .flex_col()
            .when_some(strip, |d, st| d.child(st))
            .child(head)
            .child(list)
            .into_any_element()
    }

    /// One row of the Job runs list.
    fn render_run_row(
        &self,
        run: &JobInstance,
        ix: usize,
        cols: RunCols,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let RunCols {
            show_env,
            show_job,
            job_w,
        } = cols;
        let (status_w, env_w, start_w, duration_w, reason_min) = RunCols::fixed_widths();
        let (item_cell, fixed) = (run_item_cell, run_fixed_cell);
        let cursor = self
            .state
            .run_cursor
            .as_deref()
            .or(self.state.selected_run.as_deref());
        let selected = self.state.selected_run.as_deref() == Some(run.id.as_str());
        let ring = self.list_focused && cursor == Some(run.id.as_str());
        let dim = Theme::selection_fg(selected, Theme::text_dim());
        let ink = Theme::selection_fg(selected, Theme::text());
        let id = run.id.clone();
        let reason = run_reason(run);
        let reason_cell = div()
            .id(("fabric-run-reason", ix))
            .flex_1()
            .min_w(reason_min)
            .overflow_hidden()
            .text_ellipsis()
            .whitespace_nowrap()
            .map(|d| match reason {
                RunReason::Failure(m) => {
                    let tip = m.clone();
                    d.text_color(ink)
                        .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                        .child(m)
                }
                RunReason::None => d,
            });
        let status_tip = match &run.status {
            JobStatus::Unknown(raw) => tf(
                "fabric_studio.runs.status_unrecognized_tooltip",
                &[("status", raw.as_str())],
            ),
            other => status_label(other),
        };
        let toggle_id = run.id.clone();
        let chevron_tip = if selected {
            tf(
                "fabric_studio.runs.close_details_tooltip",
                &[("shortcut", "Esc")],
            )
        } else {
            t("fabric_studio.runs.open_details_tooltip")
        };
        let status_cell = fixed(div(), status_w)
            .min_w_0()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(6.0))
            .child(
                // Disclosure: shows whether the details are open and
                // closes them without re-clicking the row.
                div()
                    .id(("fabric-run-toggle", ix))
                    .flex_none()
                    .size(s(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(s(3.0))
                    .cursor_pointer()
                    .hover(|st| st.bg(Theme::row_hover()))
                    .tooltip(move |window, cx| Tooltip::new(chevron_tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        window.focus(&this.focus_handle, cx);
                        if this.state.selected_run.as_deref() == Some(toggle_id.as_str()) {
                            this.state.close_run();
                        } else {
                            this.state.open_run(&toggle_id);
                        }
                        cx.notify();
                    }))
                    .child(icon(
                        if selected {
                            AppIcon::ChevronDown
                        } else {
                            AppIcon::ChevronRight
                        },
                        dim,
                    )),
            )
            .child(status_glyph(&run.status, selected))
            .child(
                div()
                    .id(("fabric-run-status", ix))
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(ink)
                    .tooltip(move |window, cx| Tooltip::new(status_tip.clone()).build(window, cx))
                    .child(status_label(&run.status)),
            );
        let row = div()
            .id(("fabric-run", ix))
            .flex()
            .flex_row()
            .items_center()
            .gap(s(12.0))
            .h(px(Theme::row_height()))
            .px(s(16.0))
            .border_1()
            .border_color(focus_ring(ring))
            .cursor_pointer()
            .map(|d| selectable_row(d, selected))
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(&this.focus_handle, cx);
                this.state.open_run(&id);
                cx.notify();
            }))
            .child(status_cell)
            .child(
                item_cell(div())
                    .text_color(ink)
                    .child(self.item_name(&run.item)),
            )
            .when(show_env, |d| {
                d.child(
                    // The cell lays the tag out at its own width.
                    fixed(div(), env_w)
                        .flex()
                        .flex_row()
                        .items_center()
                        .when_some(self.state.run_environment(run), |c, env| {
                            c.child(env_tag(env))
                        }),
                )
            })
            .when(show_job, |d| {
                d.child(
                    fixed(div(), job_w)
                        .text_color(dim)
                        .child(job_type_label(&run.job_type)),
                )
            })
            .child(
                fixed(div(), start_w)
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(4.0))
                    .when(run.start.is_some(), |d| d.font_family(mono()))
                    .text_color(dim)
                    .when_some(self.local_history_mark(run, ix), |d, m| d.child(m))
                    .child(
                        div().min_w_0().overflow_hidden().text_ellipsis().child(
                            run.start
                                .map(utc_short)
                                .unwrap_or_else(|| t("fabric_studio.runs.not_started")),
                        ),
                    ),
            )
            .child(
                fixed(div(), duration_w)
                    .text_right()
                    .font_family(mono())
                    .text_color(ink)
                    .child(self.run_duration_for(run, now)),
            )
            .child(reason_cell);
        row.into_any_element()
    }

    /// The timeline strip over every loaded run: lanes per item (up to
    /// [`TIMELINE_ITEM_LANES`], then "+k more"), quiet stretches shortened
    /// and shaded, overlapping marks merged into a count, a "now" line, and
    /// a one-line legend. Runs the filter hides stay, dimmed.
    fn render_run_timeline(
        &self,
        tl: &Timeline,
        all: &[JobInstance],
        visible: &BTreeSet<String>,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> Div {
        const DIMMED: f32 = 0.35;
        let per_item = !tl.lanes.is_empty();
        let (lane_h, bar_h) = if per_item { (18.0, 10.0) } else { (24.0, 10.0) };
        let label_w = 160.0;
        let track_px = (self.content_width.get()
            - Theme::scaled(32.0 + if per_item { label_w } else { 0.0 }))
        .max(Theme::scaled(200.0));
        let min_gap = Theme::scaled(6.0) / track_px;
        let cursor = self
            .state
            .run_cursor
            .as_deref()
            .or(self.state.selected_run.as_deref());
        let open = self.state.selected_run.as_deref();
        let marked = |id: &str| open == Some(id) || cursor == Some(id);
        let tip_line = |run: &JobInstance| {
            format!(
                "{} \u{00b7} {} \u{00b7} {}",
                self.item_name(&run.item),
                status_label(&run.status),
                self.run_duration_for(run, now)
            )
        };
        // Anchor a mark from whichever end keeps it inside the track.
        let place = |d: Stateful<Div>, start: f32, end: f32| {
            if start > 0.5 {
                d.right(relative(1.0 - end))
            } else {
                d.left(relative(start))
            }
        };

        let mut track = div()
            .relative()
            .flex_1()
            .min_w_0()
            .h(s(lane_h * tl.lane_count() as f32))
            .overflow_hidden()
            .border_b_1()
            .border_color(Theme::border());
        for (ix, seg) in tl.segments.iter().enumerate().filter(|(_, s)| s.compressed) {
            let tip = tf(
                "fabric_studio.runs.timeline_quiet_tooltip",
                &[(
                    "duration",
                    sqlly_fabric::jobs::format_duration(seg.end - seg.start)
                        .unwrap_or_default()
                        .as_str(),
                )],
            );
            track = track.child(
                div()
                    .id(("fabric-run-quiet", ix))
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(relative(seg.from))
                    .w(relative(seg.to - seg.from))
                    .bg(Theme::row_hover())
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)),
            );
        }
        if let Some(at) = tl.now_at {
            track = track.child(
                place(div().id("fabric-run-now").absolute(), at, at)
                    .top_0()
                    .bottom_0()
                    .w(px(1.0))
                    .bg(Theme::text_dim()),
            );
        }
        let lane_top = |lane: usize, h: f32| lane as f32 * lane_h + (lane_h - h) / 2.0;
        for (gix, group) in tl.clusters(min_gap).into_iter().enumerate() {
            let mut members: Vec<usize> = group.iter().map(|&b| tl.bars[b].index).collect();
            members.sort_by_key(|&i| std::cmp::Reverse(all[i].start));
            let any_visible = members.iter().any(|&i| visible.contains(&all[i].id));
            if let [only] = group.as_slice() {
                let bar = tl.bars[*only];
                let run = &all[bar.index];
                let sel = marked(&run.id);
                let color = bar_color(&run.status);
                let id = run.id.clone();
                let tip = tip_line(run);
                let mark = place(
                    div().id(("fabric-run-bar", gix)).absolute(),
                    bar.start,
                    bar.end,
                )
                .top(s(lane_top(bar.lane, bar_h)))
                .h(s(bar_h))
                .flex()
                .flex_row()
                .items_center()
                .cursor_pointer()
                .when(sel, |d| {
                    d.p(px(1.0))
                        .rounded(s(3.0))
                        .border_1()
                        .border_color(Theme::text())
                })
                .when(!any_visible, |d| d.opacity(DIMMED))
                .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.focus_handle, cx);
                    this.state.open_run(&id);
                    this.scroll_runs_to_cursor();
                    cx.notify();
                }));
                let fill = div().flex_1().h_full().min_w(s(3.0)).rounded(s(2.0));
                let mark = match bar.mark {
                    BarMark::Queued => mark.w(s(bar_h)).child(
                        div()
                            .size_full()
                            .rounded_full()
                            .border_2()
                            .border_color(color),
                    ),
                    BarMark::Hollow => mark
                        .w(relative(bar.end - bar.start))
                        .min_w(s(4.0))
                        .child(fill.border_1().border_color(color)),
                    BarMark::Solid | BarMark::OpenEnded => mark
                        .w(relative(bar.end - bar.start))
                        .min_w(s(4.0))
                        .child(fill.bg(color)),
                    BarMark::FailedEnd => mark
                        .w(relative(bar.end - bar.start))
                        .min_w(s(5.0))
                        .child(fill.bg(color).rounded_r(px(0.0)))
                        // A tick taller than the bar marks where it failed.
                        .child(div().flex_none().w(s(2.0)).h(s(bar_h + 4.0)).bg(color)),
                };
                track = track.child(mark);
                continue;
            }
            // Several runs would overlap: one count mark, toned by the run
            // that most needs a look, stepping through them on click.
            let start = group
                .iter()
                .map(|&b| tl.bars[b].start)
                .fold(f32::MAX, f32::min);
            let end = group.iter().map(|&b| tl.bars[b].end).fold(0.0, f32::max);
            let lane = tl.bars[group[0]].lane;
            let tone = members
                .iter()
                .map(|&i| BarTone::for_status(&all[i].status))
                .max_by_key(|tone| match tone {
                    BarTone::Failed => 2,
                    BarTone::Active => 1,
                    BarTone::Neutral => 0,
                })
                .unwrap_or(BarTone::Neutral);
            let color = match tone {
                BarTone::Failed => Theme::error(),
                BarTone::Active => Theme::info(),
                BarTone::Neutral => Theme::text_dim(),
            };
            let sel = members.iter().any(|&i| marked(&all[i].id));
            let mut tip = tf(
                "fabric_studio.runs.timeline_cluster_tooltip",
                &[("count", &members.len().to_string())],
            );
            for &i in &members {
                tip.push('\n');
                tip.push_str(&tip_line(&all[i]));
            }
            let ids: Vec<String> = members.iter().map(|&i| all[i].id.clone()).collect();
            let chip_h = 14.0;
            track = track.child(
                place(div().id(("fabric-run-cluster", gix)).absolute(), start, end)
                    .top(s(lane_top(lane, chip_h)))
                    .h(s(chip_h))
                    .w(relative(end - start))
                    .min_w(s(18.0))
                    .px(s(3.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(s(3.0))
                    .border_1()
                    .border_color(if sel { Theme::text() } else { color })
                    .bg(Theme::bg())
                    .text_color(Theme::text())
                    .text_size(px(Theme::font_size_ratio(0.8)))
                    .cursor_pointer()
                    .when(!any_visible, |d| d.opacity(DIMMED))
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        window.focus(&this.focus_handle, cx);
                        let at = this
                            .state
                            .selected_run
                            .as_ref()
                            .and_then(|open| ids.iter().position(|i| i == open));
                        let next = at.map_or(0, |p| (p + 1) % ids.len());
                        this.state.open_run(&ids[next]);
                        this.scroll_runs_to_cursor();
                        cx.notify();
                    }))
                    .child(members.len().to_string()),
            );
        }

        let text_small = px(Theme::font_size_ratio(0.88));
        let ticks_spacing = Theme::scaled(52.0) / track_px;
        let mut ticks = div().relative().flex_1().min_w_0().h(s(16.0));
        for tick in tl.ticks(8, 0.06, ticks_spacing) {
            ticks = ticks.child(
                div()
                    .absolute()
                    .left(relative(tick.at))
                    .top_0()
                    .flex()
                    .flex_col()
                    .items_start()
                    .child(div().w(px(1.0)).h(s(4.0)).bg(Theme::border()))
                    .child(div().child(utc_clock(tick.time))),
            );
        }
        let mut lanes_col = div().flex().flex_col().w(s(label_w)).flex_none();
        let lane_label = |d: Div| {
            d.h(s(lane_h))
                .flex()
                .items_center()
                .pr(s(8.0))
                .text_size(text_small)
                .text_color(Theme::text_dim())
                .overflow_hidden()
                .text_ellipsis()
                .whitespace_nowrap()
        };
        // Across workspaces, Dev and Prod items often share a name: the
        // lane says which environment it is.
        let env_lanes = self.state.runs_environment_column();
        for key in &tl.lanes {
            let env = env_lanes
                .then(|| self.state.run_environment_for(&key.workspace_id))
                .flatten();
            let name = match env {
                Some(env) => format!("{} \u{00b7} {}", self.item_name(key), env_label(env)),
                None => self.item_name(key),
            };
            lanes_col = lanes_col.child(lane_label(div()).child(name));
        }
        if tl.more_items > 0 {
            let count = tl.more_items.to_string();
            let tip = tf(
                "fabric_studio.runs.timeline_more_tooltip",
                &[("count", count.as_str())],
            );
            lanes_col = lanes_col.child(
                lane_label(div())
                    .child(tf(
                        "fabric_studio.runs.timeline_more_items",
                        &[("count", count.as_str())],
                    ))
                    .id("fabric-run-more-lane")
                    .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)),
            );
        }
        let any_cluster = tl.clusters(min_gap).iter().any(|g| g.len() > 1);
        div()
            .flex()
            .flex_col()
            .mx(s(16.0))
            .mt(s(10.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .when(per_item, |d| d.child(lanes_col))
                    .child(track),
            )
            // Hour ticks share the track's width so they line up with the
            // bars; the window's start, and its end or "now", sit below.
            .child(
                div()
                    .flex()
                    .flex_row()
                    .when(per_item, |d| d.pl(s(label_w)))
                    .font_family(mono())
                    .text_size(text_small)
                    .text_color(Theme::text_dim())
                    .child(ticks),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .mt(s(2.0))
                    .when(per_item, |d| d.pl(s(label_w)))
                    .font_family(mono())
                    .text_size(text_small)
                    .text_color(Theme::text_dim())
                    .child(div().child(utc(tl.window_start)))
                    .child(div().flex_1())
                    .child(div().child(if tl.now_at.is_some() {
                        t("fabric_studio.runs.timeline_now")
                    } else {
                        utc(tl.window_end)
                    })),
            )
            .child(run_timeline_legend(
                tl.has_compressed(),
                any_cluster,
                per_item.then_some(label_w),
            ))
    }

    /// The clicked run's detail, opened in place under its row: the full
    /// failure message (wrapped, copyable), the IDs, and the next steps.
    fn render_run_detail(
        &self,
        run: &JobInstance,
        show_job: bool,
        now: DateTime<Utc>,
        cx: &mut Context<Self>,
    ) -> Div {
        let item_key = run.item.clone();
        let item_name = self.item_name(&run.item);
        let drift = run.failure_message.as_deref().and_then(|m| {
            let ix = self
                .state
                .drift_target_for_message(m, &run.item.workspace_id)?;
            let target = self.state.drift.ready()?.get(ix)?;
            Some((
                ix,
                self.item_name(&target.lakehouse),
                target.report.table.clone(),
            ))
        });
        let missing = t("fabric_studio.runs.not_reported");
        let copy_all = tf(
            "fabric_studio.runs.copy_all_text",
            &[
                ("run_id", run.id.as_str()),
                ("item", item_name.as_str()),
                ("status", status_label(&run.status).as_str()),
                (
                    "start",
                    run.start
                        .map(utc_short)
                        .unwrap_or_else(|| t("fabric_studio.runs.not_started"))
                        .as_str(),
                ),
                ("duration", self.run_duration_for(run, now).as_str()),
                ("code", run.failure_code.as_deref().unwrap_or(&missing)),
                (
                    "activity",
                    run.root_activity_id.as_deref().unwrap_or(&missing),
                ),
                ("message", run.failure_message.as_deref().unwrap_or("")),
            ],
        );
        let portal = sqlly_fabric::portal_workspace_url(&run.item.workspace_id);
        let sample = self.state.is_sample();
        let content = div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(s(2.0))
            .pl(s(36.0))
            .pr(s(16.0))
            .pt(s(10.0))
            .pb(s(12.0))
            .when_some(run.failure_message.clone(), |d, m| {
                let copy = m.clone();
                let cut = state::looks_cut_short(&m);
                let shown = if cut {
                    format!("{}…", m.trim_end())
                } else {
                    m
                };
                d.child(
                    div()
                        .flex()
                        .flex_row()
                        .gap(s(8.0))
                        .items_start()
                        .pb(s(6.0))
                        .child(
                            div().pt(s(2.0)).flex_none().child(
                                Icon::new(IconName::CircleX)
                                    .size(px(Theme::inline_icon_size()))
                                    .text_color(Theme::error()),
                            ),
                        )
                        // Wraps at a reading width instead of running off
                        // the right edge.
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .max_w(s(640.0))
                                .whitespace_normal()
                                .child(shown)
                                .when(cut, |d| {
                                    d.child(
                                        div()
                                            .pt(s(4.0))
                                            .text_color(Theme::text_dim())
                                            .child(t("fabric_studio.runs.message_cut_short")),
                                    )
                                }),
                        )
                        .child(
                            Button::new("fabric-run-copy-message")
                                .xsmall()
                                .ghost()
                                .icon(Icon::empty().path(AppIcon::Copy.path()))
                                .tooltip(t("fabric_studio.runs.copy_message_tooltip"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy(copy.clone(), "fabric_studio.notices.copied", cx)
                                })),
                        ),
                )
            })
            .when(matches!(run.status, JobStatus::Unknown(_)), |d| {
                let raw = match &run.status {
                    JobStatus::Unknown(raw) => raw.clone(),
                    _ => String::new(),
                };
                d.child(self.fact_row(t("fabric_studio.runs.fabric_status"), raw, true, None, cx))
            })
            .when_some(run.failure_code.clone(), |d, c| {
                d.child(self.fact_row(t("fabric_studio.runs.error_code"), c, true, None, cx))
            })
            .child(self.fact_row(
                t("fabric_studio.runs.job_id"),
                run.id.clone(),
                true,
                Some("fabric-copy-job-id"),
                cx,
            ))
            .when_some(run.root_activity_id.clone(), |d, a| {
                d.child(self.fact_row(
                    t("fabric_studio.runs.root_activity"),
                    a,
                    true,
                    Some("fabric-copy-activity"),
                    cx,
                ))
            })
            .when(!show_job, |d| {
                d.child(self.fact_row(
                    t("fabric_studio.runs.job_type_label"),
                    job_type_label(&run.job_type),
                    false,
                    None,
                    cx,
                ))
            })
            .child(self.fact_row(
                t("fabric_studio.runs.invoked_label"),
                run.invoke_type.clone(),
                false,
                None,
                cx,
            ))
            .child(self.run_source_row(run, cx))
            .when_some(
                self.state
                    .definitions
                    .get(&run.item)
                    .and_then(Load::ready)
                    .and_then(|def| {
                        self.render_pipeline_dag_panel(
                            &item_name,
                            def,
                            "fabric-run-copy-mermaid",
                            cx,
                        )
                    }),
                |d, panel| d.child(div().pt(s(6.0)).child(panel)),
            )
            .child(
                // Next steps hug their labels, left-aligned.
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(s(8.0))
                    .pt(s(8.0))
                    .when_some(drift, |d, (ix, lakehouse, table)| {
                        let tip = tf(
                            "fabric_studio.runs.check_drift_tooltip",
                            &[("lakehouse", lakehouse.as_str()), ("table", table.as_str())],
                        );
                        d.child(
                            Button::new("fabric-run-check-drift")
                                .small()
                                .outline()
                                .icon(Icon::empty().path(AppIcon::DiffResults.path()))
                                .label(tf(
                                    "fabric_studio.runs.check_drift",
                                    &[("table", table.as_str())],
                                ))
                                .tooltip(tip)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if this.state.open_drift_target(ix) {
                                        this.notice = None;
                                        cx.notify();
                                    }
                                })),
                        )
                    })
                    .child(
                        Button::new("fabric-run-open-item")
                            .small()
                            .outline()
                            .label(tf(
                                "fabric_studio.runs.show_in_workspaces",
                                &[("item", item_name.as_str())],
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.select_item(item_key.clone());
                                this.select_section(Section::Inventory, cx);
                            })),
                    )
                    .child(
                        Button::new("fabric-run-open-fabric")
                            .small()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .label(t("fabric_studio.runs.open_in_fabric"))
                            .tooltip(t(if sample {
                                "fabric_studio.runs.open_in_fabric_sample"
                            } else {
                                "fabric_studio.runs.open_in_fabric_tooltip"
                            }))
                            .disabled(sample)
                            .on_click(move |_, _, cx| cx.open_url(&portal)),
                    )
                    .child(
                        Button::new("fabric-run-copy-all")
                            .small()
                            .ghost()
                            .icon(Icon::empty().path(AppIcon::Copy.path()))
                            .label(t("fabric_studio.runs.copy_all"))
                            .tooltip(t("fabric_studio.runs.copy_all_tooltip"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(copy_all.clone(), "fabric_studio.notices.copied", cx)
                            })),
                    ),
            );
        // An accent hairline ties the open detail to its selected row; the
        // raised panel fill keeps it apart from a hovered row.
        div()
            .flex()
            .flex_row()
            .bg(Theme::panel_bg())
            .border_b_1()
            .border_color(Theme::border())
            .child(div().flex_none().w(px(1.0)).bg(Theme::accent()))
            .child(content)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_job_type_column_fits_the_longest_label() {
        let w = job_type_width(["Pipeline run", "Notebook run (from pipeline)"].into_iter());
        // The old fixed 120 px cut "Notebook run (from pipeline)".
        assert!(w > 190.0, "{w}");
        assert_eq!(job_type_width(std::iter::empty()), 96.0);
        assert_eq!(
            job_type_width(["x".repeat(200).as_str()].into_iter()),
            240.0
        );
    }

    fn runs_key(state: &StudioState) -> RunsKey {
        RunsKey {
            generation: 0,
            runs_rev: state.runs_rev,
            inv_rev: state.inv_rev,
            scope: state.scope_workspaces(),
            period: state.run_view.period,
            as_of: state.run_view.as_of,
            filter: state.run_filter,
            item: state.run_item.clone(),
        }
    }

    #[test]
    fn the_runs_cache_lists_what_the_state_shows_and_finds_rows_by_id() {
        let now = Utc::now();
        let mut state = StudioState::new();
        state.load_sample(now);
        state.run_filter = RunFilter::Failed;
        let cache = RunsCache::build(&state, runs_key(&state), 1, now);
        let visible: Vec<&str> = state.visible_runs().iter().map(|r| r.id.as_str()).collect();
        assert!(!visible.is_empty());
        let cached: Vec<&str> = (0..cache.visible.len())
            .map(|pos| cache.run(pos).unwrap().id.as_str())
            .collect();
        assert_eq!(cached, visible);
        assert_eq!(cache.all.len(), state.scoped_runs().len());
        assert!(cache.all.len() > cache.visible.len());
        // The kept-history line's counts come with the cache, not per frame.
        let local = state
            .scoped_runs()
            .iter()
            .filter(|r| state.local_run_last_seen(r).is_some())
            .count();
        assert_eq!(cache.local, local);
        assert!(cache.local > 0, "the sample keeps one run only locally");
        assert_eq!(cache.outside_period, state.runs_outside_period());
        assert_eq!(cache.items, state.run_items());
        for (pos, id) in visible.iter().enumerate() {
            assert_eq!(cache.position(id), Some(pos));
        }
        // A run the filter hides has no row.
        let hidden = cache
            .all
            .iter()
            .find(|r| !cache.visible_ids.contains(&r.id))
            .unwrap();
        assert_eq!(cache.position(&hidden.id), None);
        assert!(cache.run(cache.visible.len()).is_none());
    }

    #[test]
    fn the_runs_cache_key_changes_with_what_decides_the_rows() {
        let mut state = StudioState::new();
        state.load_sample(Utc::now());
        let key = runs_key(&state);
        assert!(key == runs_key(&state));
        state.run_filter = RunFilter::Failed;
        assert!(key != runs_key(&state));
        state.run_filter = RunFilter::All;
        state.run_view.period = run_view::RunPeriod::Day;
        assert!(key != runs_key(&state));
        state.run_view.period = key.period;
        let runs = state.runs.ready().cloned().unwrap_or_default();
        state.set_runs(Load::Ready(runs));
        assert!(
            key != runs_key(&state),
            "a replaced run list is a new revision"
        );
    }

    #[test]
    fn a_runs_cache_goes_stale_only_while_a_run_is_still_going() {
        let now = Utc::now();
        let mut state = StudioState::new();
        state.load_sample(now);
        let mut cache = RunsCache::build(&state, runs_key(&state), 1, now);
        let later = now + chrono::Duration::seconds(RunsCache::REFRESH_SECS + 1);
        cache.live = false;
        assert!(!cache.is_stale(later));
        cache.live = true;
        assert!(cache.is_stale(later));
        assert!(!cache.is_stale(now));
    }
}
