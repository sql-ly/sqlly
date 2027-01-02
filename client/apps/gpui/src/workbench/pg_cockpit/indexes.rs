//! HNSW and IVFFlat indexes of one table: what they are, how much recall
//! they give up, and scripts to change them.

use gpui::prelude::*;
use gpui::{Context, Entity, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::input::InputState;
use sqlly_core::CellValue;
use sqlly_services::pg_cockpit::tuning::{
    IndexDraft, IndexProblem, RecallReport, SAMPLE_QUERIES, SearchSetting, create_index_script,
    drop_script, measure_recall, rebuild_script, setting_script, suggested_lists, sweep,
};
use sqlly_services::pg_cockpit::vectors::{IndexMethod, Metric, VectorColumn, VectorIndex};

use super::super::kit::{self, CancelOnDrop, Load};
use super::search::metric_name;
use super::{Target, ui};
use crate::localization;

/// The recall the recommendation aims for.
const GOAL: f64 = 0.95;
const NEIGHBOURS: [usize; 3] = [10, 20, 100];

struct Asking {
    index: VectorIndex,
    settings: Vec<SearchSetting>,
}

pub(super) struct IndexesPane {
    target: Target,
    column: VectorColumn,
    indexes: Vec<VectorIndex>,
    grid: ui::Grid,
    k: usize,
    asking: Option<Asking>,
    /// The index the report belongs to.
    measured: Option<VectorIndex>,
    report: Load<RecallReport>,
    report_grid: ui::Grid,
    /// Why this connection may not try other settings.
    locked: bool,
    method: IndexMethod,
    metric: Metric,
    m: Entity<InputState>,
    ef_construction: Entity<InputState>,
    lists: Entity<InputState>,
    problem: Option<String>,
    _work: Option<CancelOnDrop>,
}

fn method_name(method: IndexMethod) -> &'static str {
    match method {
        IndexMethod::Hnsw => "HNSW",
        IndexMethod::Ivfflat => "IVFFlat",
    }
}

fn percent(share: f64) -> String {
    format!("{} %", localization::decimal(share * 100.0, 1))
}

/// The search setting of the session, in words.
fn current_setting(method: IndexMethod, value: i64) -> String {
    let parameter = SearchSetting::parameter(method);
    // The default since pgvector 1.0.
    if method == IndexMethod::Ivfflat && value == -1 {
        return localization::format(
            "workbench.pg_cockpit.indexes.current_setting_auto",
            &[("parameter", parameter)],
        );
    }
    localization::format(
        "workbench.pg_cockpit.indexes.current_setting",
        &[
            ("parameter", parameter.to_string()),
            ("value", value.to_string()),
        ],
    )
}

fn problem_text(problem: IndexProblem) -> String {
    match problem {
        IndexProblem::NoDimensions => {
            localization::text("workbench.pg_cockpit.indexes.no_dimensions")
        }
        IndexProblem::TooManyDimensions(limit) => localization::format(
            "workbench.pg_cockpit.indexes.too_many_dimensions",
            &[("limit", localization::count(limit))],
        ),
        IndexProblem::NeedsVersion(major, minor) => localization::format(
            "workbench.pg_cockpit.shared.needs_version",
            &[
                ("extension", "pgvector".to_string()),
                ("version", format!("{major}.{minor}")),
            ],
        ),
        IndexProblem::MetricNotSupported => {
            localization::text("workbench.pg_cockpit.indexes.metric_not_supported")
        }
        IndexProblem::BadM => localization::text("workbench.pg_cockpit.indexes.bad_m"),
        IndexProblem::BadEfConstruction => {
            localization::text("workbench.pg_cockpit.indexes.bad_ef_construction")
        }
        IndexProblem::BadLists => localization::text("workbench.pg_cockpit.indexes.bad_lists"),
    }
}

impl IndexesPane {
    pub fn new(
        target: Target,
        column: VectorColumn,
        all: &[VectorIndex],
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let indexes: Vec<VectorIndex> = all
            .iter()
            .filter(|i| {
                i.target.schema == column.target.schema && i.target.table == column.target.table
            })
            .cloned()
            .collect();
        let rows = indexes
            .iter()
            .map(|i| {
                vec![
                    ui::string(i.name.clone()),
                    ui::string(method_name(i.method)),
                    ui::string(i.target.expr.clone()),
                    ui::string(metric_name(i.metric)),
                    ui::string(i.options.join(", ")),
                    ui::optional(i.bytes.map(crate::number_format::short_bytes)),
                    ui::whole(i.scans),
                    ui::string(ui::yes_no(i.valid)),
                ]
            })
            .collect();
        let table = ui::table(
            vec![
                localization::text("workbench.pg_cockpit.shared.name"),
                localization::text("workbench.pg_cockpit.indexes.method"),
                localization::text("workbench.pg_cockpit.vectors.column"),
                localization::text("workbench.pg_cockpit.indexes.metric"),
                localization::text("workbench.pg_cockpit.indexes.options"),
                localization::text("workbench.pg_cockpit.indexes.size"),
                localization::text("workbench.pg_cockpit.indexes.scans"),
                localization::text("workbench.pg_cockpit.indexes.usable"),
            ],
            rows,
        );
        let lists = suggested_lists(column.size.rows).to_string();
        let metric = Metric::choices(column.target.kind, column.version)
            .first()
            .copied()
            .unwrap_or(Metric::Cosine);
        let mut this = Self {
            grid: ui::grid(&table, cx),
            m: ui::text_input("16", window, cx),
            ef_construction: ui::text_input("64", window, cx),
            lists: ui::text_input(&lists, window, cx),
            target,
            column,
            indexes,
            k: NEIGHBOURS[0],
            asking: None,
            measured: None,
            report: Load::Idle,
            report_grid: None,
            locked: true,
            method: IndexMethod::Hnsw,
            metric,
            problem: None,
            _work: None,
        };
        this.refresh();
        this
    }

    /// Go by the connection and its safety settings as they are now.
    fn refresh(&mut self) {
        self.target.refresh();
        let limits = self.target.limits();
        self.locked = limits.production || limits.reads_only;
    }

    /// Other settings always need a yes: they change a session.
    fn ask(&mut self, index: VectorIndex, settings: Vec<SearchSetting>, cx: &mut Context<Self>) {
        let expensive = index.size.is_expensive(SAMPLE_QUERIES as u64);
        let asking = Asking { index, settings };
        if asking.settings.is_empty() && !expensive {
            self.measure(asking, cx);
        } else {
            self.asking = Some(asking);
        }
    }

    fn measure(&mut self, asking: Asking, cx: &mut Context<Self>) {
        self.asking = None;
        self.refresh();
        if self.locked && !asking.settings.is_empty() {
            // The page says why next to the button.
            return;
        }
        self.report = Load::Loading;
        self.report_grid = None;
        self.measured = Some(asking.index.clone());
        let executor = self
            .target
            .ctx
            .services(&self.target.profile)
            .queries
            .clone();
        let (profile, k, locked) = (self.target.profile.clone(), self.k, self.locked);
        let mask = kit::error_mask(&profile);
        let work = kit::run_signed(
            &self.target.ctx,
            [profile],
            cx,
            move |[profile], cancel| {
                let Asking { index, settings } = asking;
                measure_recall(executor, profile, index, k, settings, locked, mask, cancel)
            },
            |this: &mut Self, result, cx| {
                this.report = match result {
                    Ok(report) => {
                        this.report_grid = report_grid(&report, cx);
                        Load::Ready(report)
                    }
                    Err(error) => Load::Error(error),
                };
            },
        );
        self._work = Some(work);
    }

    fn question(&self, asking: &Asking, cx: &mut Context<Self>) -> gpui::AnyElement {
        let go = |this: &mut Self, _: &mut Window, cx: &mut Context<Self>| {
            if let Some(asking) = this.asking.take() {
                this.measure(asking, cx);
            }
        };
        let stop = |this: &mut Self, _: &mut Context<Self>| this.asking = None;
        let size = asking.index.size;
        if asking.settings.is_empty() {
            return ui::scan_question(size, SAMPLE_QUERIES as u64, cx, go, stop);
        }
        let unknown = || localization::text("workbench.pg_cockpit.shared.unknown");
        ui::question(
            localization::format(
                "workbench.pg_cockpit.indexes.compare_question",
                &[
                    ("connection", self.target.profile.name.clone()),
                    (
                        "parameter",
                        SearchSetting::parameter(asking.index.method).to_string(),
                    ),
                    ("count", localization::count(asking.settings.len())),
                    ("queries", localization::count(SAMPLE_QUERIES)),
                    ("rows", size.rows.map_or_else(unknown, localization::count)),
                    (
                        "size",
                        size.bytes
                            .map_or_else(unknown, crate::number_format::short_bytes),
                    ),
                ],
            ),
            localization::text("workbench.pg_cockpit.indexes.compare"),
            cx,
            go,
            stop,
        )
    }

    fn draft(&self, cx: &Context<Self>) -> IndexDraft {
        // Zero is outside every range, so a typo is reported as one.
        let number = |input: &Entity<InputState>| {
            ui::input_text(input, cx).trim().parse::<u32>().unwrap_or(0)
        };
        IndexDraft {
            method: self.method,
            metric: self.metric,
            m: number(&self.m),
            ef_construction: number(&self.ef_construction),
            lists: number(&self.lists),
        }
    }

    fn selected_index(&self, index: &VectorIndex, cx: &mut Context<Self>) -> gpui::Div {
        let settings = sweep(index, self.k);
        let compare = settings.clone();
        let (current, all) = (index.clone(), index.clone());
        let remove = index.clone();
        let rebuild = rebuild_script(index, self.target.env.version);
        let title = index.name.clone();
        let too_old = rebuild.is_none();
        let this = cx.entity().downgrade();
        let busy = self.report.is_loading() || !index.valid;
        let setting = index
            .current
            .map(|value| ui::note(current_setting(index.method, value)));
        ui::column()
            .child(ui::heading(index.name.clone()))
            .children(index.target.predicate.clone().map(ui::code))
            .children(setting)
            .when(!index.valid, |d| {
                d.child(ui::warning(localization::text(
                    "workbench.pg_cockpit.indexes.not_valid",
                )))
            })
            .child(
                ui::row()
                    .child(ui::labeled(
                        localization::text("workbench.pg_cockpit.indexes.neighbours"),
                        crate::segmented::segmented_control(
                            "pg-cockpit-neighbours",
                            NEIGHBOURS.map(|k| (k, localization::count(k))),
                            self.k,
                            move |k, _, cx| {
                                let _ = this.update(cx, |this: &mut Self, cx| {
                                    this.k = k;
                                    this.asking = None;
                                    cx.notify();
                                });
                            },
                        ),
                    ))
                    .child(
                        Button::new("pg-cockpit-measure")
                            .primary()
                            .label(localization::text("workbench.pg_cockpit.indexes.measure"))
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ask(current.clone(), Vec::new(), cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-compare")
                            .label(localization::text("workbench.pg_cockpit.indexes.compare"))
                            .disabled(busy || self.locked || settings.is_empty())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.ask(all.clone(), compare.clone(), cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-rebuild")
                            .label(rebuild_label())
                            .disabled(too_old)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(script) = &rebuild {
                                    this.target.open(title.clone(), script.clone(), cx);
                                }
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-drop-index")
                            .label(localization::text("workbench.pg_cockpit.indexes.drop"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.target
                                    .open(remove.name.clone(), drop_script(&remove), cx);
                            })),
                    ),
            )
            .when(too_old, |d| {
                d.child(ui::note(format!(
                    "{}: {}",
                    rebuild_label(),
                    localization::format(
                        "workbench.pg_cockpit.shared.needs_version",
                        &[("extension", "PostgreSQL"), ("version", "14")],
                    )
                )))
            })
            .when(self.locked, |d| {
                d.child(ui::note(localization::text(
                    "workbench.pg_cockpit.indexes.compare_locked",
                )))
            })
    }

    fn report_view(&self, cx: &mut Context<Self>) -> Option<gpui::Div> {
        let index = self.measured.as_ref()?;
        let report = match &self.report {
            Load::Idle => return None,
            Load::Loading => return Some(ui::column().child(kit::loading())),
            Load::Error(error) => return Some(ui::column().child(kit::error_block(error))),
            Load::Ready(report) => report,
        };
        let view = ui::column().child(ui::heading(localization::format(
            "workbench.pg_cockpit.indexes.recall_of",
            &[("name", index.name.as_str())],
        )));
        if report.queries == 0 {
            return Some(view.child(ui::note(if index.size.sampled_by_page() {
                ui::empty_sample()
            } else {
                localization::text("workbench.pg_cockpit.indexes.no_rows")
            })));
        }
        let view = view
            .child(ui::note(localization::format(
                "workbench.pg_cockpit.indexes.recall_basis",
                &[
                    ("queries", localization::count(report.queries)),
                    ("k", localization::count(report.k)),
                ],
            )))
            .children(ui::grid_view(&self.report_grid, 190.0));
        let compared = report.measurements.iter().any(|m| m.setting.is_some());
        if !compared {
            return Some(view);
        }
        Some(match report.first_reaching(GOAL) {
            Some(setting) => view
                .child(localization::format(
                    "workbench.pg_cockpit.indexes.recommended",
                    &[("setting", setting.assignment()), ("goal", percent(GOAL))],
                ))
                .child(
                    ui::row().child(
                        Button::new("pg-cockpit-use-setting")
                            .label(localization::text(
                                "workbench.pg_cockpit.indexes.setting_script",
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                let script = setting_script(setting, &this.target.env.database);
                                this.target.open(setting.assignment(), script, cx);
                            })),
                    ),
                ),
            None => view.child(ui::warning(localization::format(
                "workbench.pg_cockpit.indexes.goal_missed",
                &[("goal", percent(GOAL))],
            ))),
        })
    }

    fn create_form(&self, cx: &mut Context<Self>) -> gpui::Div {
        let this = cx.entity().downgrade();
        let methods = crate::segmented::segmented_control(
            "pg-cockpit-index-method",
            [IndexMethod::Hnsw, IndexMethod::Ivfflat].map(|m| (m, method_name(m))),
            self.method,
            move |method, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    this.method = method;
                    this.problem = None;
                    cx.notify();
                });
            },
        );
        let this = cx.entity().downgrade();
        let metrics = crate::segmented::segmented_control(
            "pg-cockpit-index-metric",
            Metric::choices(self.column.target.kind, self.column.version)
                .into_iter()
                .map(|metric| (metric, metric_name(metric))),
            self.metric,
            move |metric, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    this.metric = metric;
                    this.problem = None;
                    cx.notify();
                });
            },
        );
        let options = match self.method {
            IndexMethod::Hnsw => ui::row()
                .child(ui::labeled_input("m", &self.m))
                .child(ui::labeled_input("ef_construction", &self.ef_construction)),
            IndexMethod::Ivfflat => ui::row().child(ui::labeled_input("lists", &self.lists)),
        };
        ui::column()
            .child(ui::heading(localization::format(
                "workbench.pg_cockpit.indexes.new_index",
                &[("column", self.column.title())],
            )))
            .child(ui::row().child(methods).child(metrics))
            .child(options)
            .child(ui::note(localization::text(match self.method {
                IndexMethod::Hnsw => "workbench.pg_cockpit.indexes.hnsw_note",
                IndexMethod::Ivfflat => "workbench.pg_cockpit.indexes.ivfflat_note",
            })))
            .children(self.problem.clone().map(ui::problem))
            .child(
                ui::row().child(
                    Button::new("pg-cockpit-create-index")
                        .label(localization::text("workbench.pg_cockpit.indexes.create"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            match create_index_script(&this.column, &this.draft(cx)) {
                                Ok(script) => {
                                    this.problem = None;
                                    this.target.open(this.column.title(), script, cx);
                                }
                                Err(problem) => this.problem = Some(problem_text(problem)),
                            }
                            cx.notify();
                        })),
                ),
            )
    }
}

fn report_grid(report: &RecallReport, cx: &mut Context<IndexesPane>) -> ui::Grid {
    let rows = report
        .measurements
        .iter()
        .map(|m| {
            vec![
                ui::string(m.setting.map_or_else(
                    || localization::text("workbench.pg_cockpit.indexes.as_configured"),
                    SearchSetting::assignment,
                )),
                ui::optional(m.recall.map(percent)),
                ui::optional(m.average_ms.map(search_time)),
                m.used_index
                    .map_or(CellValue::Null, |used| ui::string(ui::yes_no(used))),
                ui::string(if m.best_trade {
                    ui::yes_no(true)
                } else {
                    String::new()
                }),
            ]
        })
        .collect();
    let table = ui::table(
        vec![
            localization::text("workbench.pg_cockpit.indexes.setting"),
            localization::text("workbench.pg_cockpit.indexes.recall"),
            localization::text("workbench.pg_cockpit.indexes.time"),
            localization::text("workbench.pg_cockpit.indexes.used"),
            localization::text("workbench.pg_cockpit.indexes.best_trade"),
        ],
        rows,
    );
    ui::grid(&table, cx)
}

impl Render for IndexesPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh();
        let picked = ui::selected(&self.grid, cx)
            .and_then(|i| self.indexes.get(i))
            .or_else(|| self.indexes.first())
            .cloned();
        let body = ui::column();
        let body = match picked {
            Some(index) => body
                .children(ui::grid_view(&self.grid, 150.0))
                .child(self.selected_index(&index, cx)),
            None => body.child(ui::note(localization::text(
                "workbench.pg_cockpit.indexes.none",
            ))),
        };
        let question = self.asking.as_ref().map(|asking| self.question(asking, cx));
        let report = self.report_view(cx);
        body.children(question)
            .children(report)
            .child(self.create_form(cx))
    }
}

fn rebuild_label() -> String {
    localization::text("workbench.pg_cockpit.indexes.rebuild")
}

/// A search by an index often takes far less than a millisecond.
fn search_time(ms: f64) -> String {
    if ms < 1.0 {
        format!("{ms:.2} ms")
    } else {
        crate::number_format::millis(ms)
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::super::test_support;
    use super::*;
    use crate::connection::ConnectionStore;

    #[test]
    fn a_short_search_does_not_read_as_no_time() {
        assert_eq!(search_time(0.034), "0.03 ms");
        assert_eq!(search_time(12.34), "12.3 ms");
    }

    #[gpui::test]
    fn a_connection_limited_while_the_page_is_open_keeps_its_settings(cx: &mut TestAppContext) {
        let target = test_support::silent_target();
        let mut profile = target.profile.clone();
        let id = profile.id.0;
        ConnectionStore::global().change_in_memory(id, Some(profile.clone()));
        let (window, pane) = test_support::mount(cx, move |window, cx| {
            IndexesPane::new(target, test_support::column(), &[], window, cx)
        });
        let asking = || {
            let index = test_support::index();
            let settings = sweep(&index, 10);
            assert!(!settings.is_empty());
            Asking { index, settings }
        };
        window
            .update(cx, |_, _, cx| {
                pane.update(cx, |pane, cx| {
                    pane.measure(asking(), cx);
                    assert!(pane.report.is_loading(), "still allowed");
                    pane.report = Load::Idle;
                    pane._work = None;

                    profile.enforce_read_only = true;
                    ConnectionStore::global().change_in_memory(id, Some(profile));
                    pane.measure(asking(), cx);
                    assert!(pane.locked);
                    assert!(!pane.report.is_loading() && pane._work.is_none());
                })
            })
            .unwrap();
        ConnectionStore::global().change_in_memory(id, None);
    }

    #[test]
    fn automatic_probes_are_explained_and_a_number_is_shown() {
        let automatic = current_setting(IndexMethod::Ivfflat, -1);
        assert!(!automatic.contains("{value}"));
        assert_ne!(
            automatic,
            localization::format(
                "workbench.pg_cockpit.indexes.current_setting",
                &[("parameter", "ivfflat.probes"), ("value", "-1")],
            )
        );
        assert!(current_setting(IndexMethod::Hnsw, 80).contains("80"));
    }
}
