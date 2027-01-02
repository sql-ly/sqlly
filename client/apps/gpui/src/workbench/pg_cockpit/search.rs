//! Nearest rows of a row or a pasted vector, alone or fused with full-text
//! search.

use std::sync::Arc;

use gpui::prelude::*;
use gpui::{Context, Entity, Render, Window};
use gpui_component::Disableable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{InputState, Textarea, TextareaState};
use sqlly_core::CellValue;
use sqlly_services::masking::MASKED;
use sqlly_services::pg_cockpit::tuning::sample_sql;
use sqlly_services::pg_cockpit::vectors::{
    Accuracy, Metric, QueryVector, TextQuery, VectorColumn, VectorError, VectorIndex, has_index,
    hybrid_sql, parse_vector, read_hits, script_sql, search_sql,
};
use sqlly_services::tool_read::ToolTable;

use super::super::kit::{self, CancelOnDrop, Load};
use super::ui::{Choice, Hidden};
use super::{Target, ui};
use crate::localization;

const LIMIT: usize = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Row,
    Pasted,
}

struct Planned {
    sql: String,
    hybrid: bool,
    label: Option<String>,
    /// Full reads of the table, as far as the indexes tell.
    passes: u64,
}

pub(super) struct SearchPane {
    target: Target,
    column: VectorColumn,
    indexes: Arc<Vec<VectorIndex>>,
    hidden: Hidden,
    metric: Metric,
    source: Source,
    key: Vec<(String, Entity<InputState>)>,
    pasted: Entity<TextareaState>,
    label: Choice,
    /// Columns full-text search may read, and whether each is a tsvector.
    text_columns: Vec<(String, bool)>,
    text: Choice,
    words: Entity<InputState>,
    config: Entity<InputState>,
    exact: bool,
    asking: Option<Planned>,
    /// The question before a random row that takes a full read.
    asking_sample: bool,
    problem: Option<String>,
    result: Load<usize>,
    /// Real keys of the rows in the grid.
    keys: Vec<Vec<String>>,
    grid: ui::Grid,
    _work: Option<CancelOnDrop>,
}

pub(super) fn metric_name(metric: Metric) -> String {
    match metric {
        Metric::Cosine => localization::text("workbench.pg_cockpit.vectors.cosine"),
        Metric::L2 => localization::text("workbench.pg_cockpit.vectors.euclidean"),
        Metric::InnerProduct => localization::text("workbench.pg_cockpit.vectors.inner_product"),
        Metric::L1 => localization::text("workbench.pg_cockpit.vectors.taxicab"),
        Metric::Hamming => "Hamming".to_string(),
        Metric::Jaccard => "Jaccard".to_string(),
    }
}

/// Columns whose values may label a row.
pub(super) fn label_choice(
    column: &VectorColumn,
    hidden: &Hidden,
    window: &mut Window,
    cx: &mut gpui::App,
) -> Choice {
    let names = column
        .others
        .iter()
        .filter(|(name, _)| !hidden.hides(&column.target, name))
        .map(|(name, _)| name.clone())
        .collect();
    Choice::new(names, None, window, cx)
}

impl SearchPane {
    pub fn new(
        target: Target,
        column: VectorColumn,
        indexes: Arc<Vec<VectorIndex>>,
        hidden: Hidden,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let key = ui::key_names(&column.target.key)
            .into_iter()
            .map(|name| (name, ui::text_input("", window, cx)))
            .collect();
        // Which rows match a word tells what a masked column holds.
        let text_columns: Vec<(String, bool)> = column
            .text_columns()
            .into_iter()
            .filter(|(name, _)| !hidden.hides(&column.target, name))
            .collect();
        let text = Choice::new(
            text_columns.iter().map(|(name, _)| name.clone()).collect(),
            None,
            window,
            cx,
        );
        // Start with the metric an index already answers.
        let choices = Metric::choices(column.target.kind, column.version);
        let metric = choices
            .iter()
            .copied()
            .find(|metric| has_index(&column, *metric, &indexes))
            .or_else(|| choices.first().copied())
            .unwrap_or(Metric::Cosine);
        Self {
            label: label_choice(&column, &hidden, window, cx),
            pasted: cx.new(|cx| TextareaState::new(window, cx).auto_grow(2, 6)),
            words: ui::text_input("", window, cx),
            config: ui::text_input("english", window, cx),
            target,
            column,
            indexes,
            hidden,
            metric,
            source: Source::Row,
            key,
            text_columns,
            text,
            exact: false,
            asking: None,
            asking_sample: false,
            problem: None,
            result: Load::Idle,
            keys: Vec::new(),
            grid: None,
            _work: None,
        }
    }

    pub fn set_key(&mut self, key: &[String], window: &mut Window, cx: &mut Context<Self>) {
        self.source = Source::Row;
        for ((_, input), value) in self.key.iter().zip(key) {
            input.update(cx, |input, cx| {
                input.set_value(value.clone(), window, cx);
            });
        }
    }

    fn query_vector(&self, cx: &Context<Self>) -> Result<QueryVector, String> {
        match self.source {
            Source::Row => {
                let key: Vec<String> = self
                    .key
                    .iter()
                    .map(|(_, input)| ui::input_text(input, cx))
                    .collect();
                if key.iter().any(String::is_empty) {
                    return Err(localization::text(
                        "workbench.pg_cockpit.search.key_missing",
                    ));
                }
                Ok(QueryVector::Row(key))
            }
            Source::Pasted => {
                let text = self.pasted.read(cx).value().to_string();
                parse_vector(&text, &self.column).map_err(|error| match error {
                    VectorError::Empty => {
                        localization::text("workbench.pg_cockpit.search.vector_empty")
                    }
                    VectorError::NotANumber(at) => localization::format(
                        "workbench.pg_cockpit.search.vector_not_number",
                        &[("position", localization::count(at))],
                    ),
                    VectorError::WrongLength { expected, found } => localization::format(
                        "workbench.pg_cockpit.search.vector_length",
                        &[
                            ("expected", localization::count(expected)),
                            ("found", localization::count(found)),
                        ],
                    ),
                })
            }
        }
    }

    fn plan(&self, cx: &Context<Self>) -> Result<Planned, String> {
        let query = self.query_vector(cx)?;
        let label = self.label.name(cx);
        let words = ui::input_text(&self.words, cx).trim().to_string();
        let accuracy = if self.exact {
            Accuracy::Exact
        } else {
            Accuracy::AsPlanned
        };
        let indexed = has_index(&self.column, self.metric, &self.indexes);
        let mut passes = u64::from(self.exact || !indexed);
        let target = &self.column.target;
        let text = self.text.index(cx).and_then(|i| self.text_columns.get(i));
        let sql = match text {
            Some((column, is_tsvector)) => {
                if words.is_empty() {
                    return Err(localization::text(
                        "workbench.pg_cockpit.search.words_missing",
                    ));
                }
                // A text index may answer it; nothing here knows.
                passes = u64::from(!indexed) + 1;
                hybrid_sql(
                    target,
                    self.metric,
                    &query,
                    &TextQuery {
                        column: column.clone(),
                        is_tsvector: *is_tsvector,
                        config: ui::input_text(&self.config, cx).trim().to_string(),
                        words,
                    },
                    label.as_deref(),
                    LIMIT,
                    self.target.env.version,
                )
            }
            None => search_sql(
                target,
                self.metric,
                &query,
                label.as_deref(),
                LIMIT,
                accuracy,
            ),
        };
        Ok(Planned {
            sql: sql
                .ok_or_else(|| localization::text("workbench.pg_cockpit.search.key_missing"))?,
            hybrid: text.is_some(),
            label,
            passes,
        })
    }

    /// Go by the connection and the masking rules as they are now. Says
    /// whether they hide a column the search reads since this pane was made;
    /// the page then replaces it.
    fn masked_since(&mut self, cx: &Context<Self>) -> bool {
        self.target.refresh();
        self.hidden.refresh(&self.target.profile);
        let (label, text) = (self.label.name(cx), self.text.name(cx));
        [Some(&self.column.column), label.as_ref(), text.as_ref()]
            .into_iter()
            .flatten()
            .any(|name| self.hidden.hides(&self.column.target, name))
    }

    pub fn start(&mut self, cx: &mut Context<Self>) {
        self.asking = None;
        self.asking_sample = false;
        self.problem = None;
        match self.plan(cx) {
            Ok(plan) if plan.passes > 0 && self.column.size.is_expensive(plan.passes) => {
                self.asking = Some(plan);
            }
            Ok(plan) => self.run(plan, cx),
            Err(problem) => self.problem = Some(problem),
        }
    }

    fn forget_result(&mut self) {
        self.asking = None;
        self._work = None;
        self.grid = None;
        self.keys.clear();
        self.result = Load::Idle;
    }

    fn run(&mut self, plan: Planned, cx: &mut Context<Self>) {
        self.forget_result();
        if self.masked_since(cx) {
            return;
        }
        self.result = Load::Loading;
        let read = kit::run_read(
            &self.target.ctx,
            &self.target.profile,
            plan.sql,
            cx,
            move |this: &mut Self, result, cx| match result {
                Ok(table) => {
                    let hits = read_hits(&table, &this.column.target.key);
                    this.keys = hits.into_iter().map(|hit| hit.key).collect();
                    this.result = Load::Ready(this.keys.len());
                    let shown = this.shown(&table, plan.hybrid, plan.label.as_deref());
                    this.grid = ui::grid(&shown, cx);
                }
                Err(error) => this.result = Load::Error(error),
            },
        );
        self._work = Some(read);
    }

    /// The result with masked keys, under the names of the table's columns.
    fn shown(&self, table: &ToolTable, hybrid: bool, label: Option<&str>) -> ToolTable {
        let target = &self.column.target;
        let mut columns = ui::key_names(&target.key);
        columns.extend(label.map(ToString::to_string));
        let figures: &[&str] = if hybrid {
            &["score", "vector_rank", "text_rank"]
        } else {
            &["distance"]
        };
        columns.extend(figures.iter().map(|name| match *name {
            "score" => localization::text("workbench.pg_cockpit.search.score"),
            "vector_rank" => localization::text("workbench.pg_cockpit.search.vector_rank"),
            "text_rank" => localization::text("workbench.pg_cockpit.search.text_rank"),
            _ => localization::text("workbench.pg_cockpit.search.distance"),
        }));
        let rows = (0..table.rows.len())
            .filter_map(|row| {
                let key = target.key.read(table, row)?;
                let mut cells: Vec<CellValue> = self
                    .hidden
                    .key_cells(target, &key)
                    .into_iter()
                    .map(CellValue::String)
                    .collect();
                if label.is_some() {
                    cells.push(
                        table
                            .cell(row, &["label"])
                            .cloned()
                            .unwrap_or(CellValue::Null),
                    );
                }
                cells.extend(figures.iter().map(|name| {
                    table
                        .cell(row, &[*name])
                        .cloned()
                        .unwrap_or(CellValue::Null)
                }));
                Some(cells)
            })
            .collect();
        ui::table(columns, rows)
    }

    fn random_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.asking = None;
        self.asking_sample = false;
        self.problem = None;
        // This read takes the place of a search that still runs.
        if self.result.is_loading() {
            self._work = None;
            self.result = Load::Idle;
        }
        if self.masked_since(cx) || self.hidden.hides_key(&self.column.target) {
            return;
        }
        let sql = sample_sql(&self.column.target, self.column.size, 1, &[]);
        let window = window.window_handle();
        let read = kit::run_read(
            &self.target.ctx,
            &self.target.profile,
            sql,
            cx,
            move |this: &mut Self, result, cx| match result {
                Ok(table) => match this.column.target.key.read(&table, 0) {
                    Some(key) => {
                        let view = cx.entity().downgrade();
                        // The view is being updated here.
                        cx.defer(move |cx| {
                            let _ = window.update(cx, |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.set_key(&key, window, cx);
                                    cx.notify();
                                });
                            });
                        });
                    }
                    None => {
                        this.problem = Some(if this.column.size.sampled_by_page() {
                            ui::empty_sample()
                        } else {
                            localization::text("workbench.pg_cockpit.search.no_row")
                        });
                    }
                },
                Err(error) => this.result = Load::Error(error),
            },
        );
        self._work = Some(read);
    }

    fn open_as_query(&mut self, cx: &mut Context<Self>) {
        match self.plan(cx) {
            Ok(plan) => {
                let key = &self.column.target.key;
                let script = script_sql(&plan.sql, key, plan.label.as_deref(), plan.hybrid);
                self.target.open(self.column.title(), script, cx);
            }
            Err(problem) => self.problem = Some(problem),
        }
    }
}

impl Render for SearchPane {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let target = &self.column.target;
        // A filled-in key would show the value the rules hide.
        let key_hidden = self.hidden.hides_key(target);
        let indexed = has_index(&self.column, self.metric, &self.indexes);
        let this = cx.entity().downgrade();
        let sources = crate::segmented::segmented_control(
            "pg-cockpit-search-source",
            [
                (
                    Source::Row,
                    localization::text("workbench.pg_cockpit.search.from_row"),
                ),
                (
                    Source::Pasted,
                    localization::text("workbench.pg_cockpit.search.from_vector"),
                ),
            ],
            self.source,
            move |source, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    this.source = source;
                    this.problem = None;
                    cx.notify();
                });
            },
        );
        let this = cx.entity().downgrade();
        let metrics = crate::segmented::segmented_control(
            "pg-cockpit-search-metric",
            Metric::choices(target.kind, self.column.version)
                .into_iter()
                .map(|metric| (metric, metric_name(metric))),
            self.metric,
            move |metric, _, cx| {
                let _ = this.update(cx, |this: &mut Self, cx| {
                    // The distances on screen are by the other metric.
                    if this.metric != metric {
                        this.metric = metric;
                        this.forget_result();
                    }
                    cx.notify();
                });
            },
        );
        let query = match self.source {
            Source::Row => ui::row()
                .children(
                    self.key
                        .iter()
                        .map(|(name, input)| ui::labeled_input(name.clone(), input)),
                )
                .child(
                    Button::new("pg-cockpit-random-row")
                        .label(localization::text("workbench.pg_cockpit.search.random_row"))
                        .disabled(key_hidden)
                        .on_click(cx.listener(|this, _, window, cx| {
                            if this.column.size.sample_is_expensive() {
                                this.asking = None;
                                this.asking_sample = true;
                            } else {
                                this.random_row(window, cx);
                            }
                            cx.notify();
                        })),
                ),
            Source::Pasted => ui::labeled(
                localization::text("workbench.pg_cockpit.search.vector"),
                Textarea::new(&self.pasted).font_family(crate::theme::Theme::editor_font_family()),
            )
            .w_full(),
        };
        let hybrid = self.text.index(cx).is_some();
        let form = ui::column()
            .child(ui::row().child(sources).child(metrics))
            .child(query)
            .child(
                ui::row()
                    .child(ui::labeled(
                        localization::text("workbench.pg_cockpit.search.label"),
                        self.label.optional_view(ui::no_label()),
                    ))
                    .when(!self.text_columns.is_empty(), |row| {
                        row.child(ui::labeled(
                            localization::text("workbench.pg_cockpit.search.text_column"),
                            self.text.optional_view(localization::text(
                                "workbench.pg_cockpit.search.no_text",
                            )),
                        ))
                    })
                    .when(hybrid, |row| {
                        row.child(ui::labeled_input(
                            localization::text("workbench.pg_cockpit.search.words"),
                            &self.words,
                        ))
                        .child(ui::labeled_input(
                            localization::text("workbench.pg_cockpit.search.language"),
                            &self.config,
                        ))
                    }),
            )
            .when(!hybrid, |form| {
                form.child(crate::form_controls::checkbox_row(
                    Checkbox::new("pg-cockpit-exact")
                        .checked(self.exact)
                        .label(localization::text("workbench.pg_cockpit.search.exact"))
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            this.exact = *checked;
                            cx.notify();
                        })),
                ))
            })
            .when(hybrid || !self.exact, |form| {
                form.child(ui::note(localization::text(if indexed {
                    "workbench.pg_cockpit.search.uses_index"
                } else {
                    "workbench.pg_cockpit.search.no_index"
                })))
            })
            .child(
                ui::row()
                    .child(
                        Button::new("pg-cockpit-search")
                            .primary()
                            .label(localization::text("workbench.pg_cockpit.search.run"))
                            .disabled(self.result.is_loading())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.start(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("pg-cockpit-search-sql")
                            .label(localization::text("workbench.pg_cockpit.shared.open_query"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.open_as_query(cx);
                                cx.notify();
                            })),
                    )
                    .children((!key_hidden).then(|| {
                        let picked = ui::selected(&self.grid, cx)
                            .and_then(|i| self.keys.get(i))
                            .cloned();
                        Button::new("pg-cockpit-search-selected")
                            .label(localization::text(
                                "workbench.pg_cockpit.search.from_selected",
                            ))
                            .disabled(picked.is_none())
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(key) = &picked {
                                    this.set_key(key, window, cx);
                                    this.start(cx);
                                    cx.notify();
                                }
                            }))
                    })),
            );
        let form = form
            .children(self.problem.clone().map(ui::problem))
            .children(self.asking_sample.then(|| {
                ui::scan_question(
                    self.column.size,
                    1,
                    cx,
                    |this: &mut Self, window, cx| this.random_row(window, cx),
                    |this, _| this.asking_sample = false,
                )
            }))
            .children(self.asking.as_ref().map(|plan| {
                ui::scan_question(
                    self.column.size,
                    plan.passes,
                    cx,
                    |this: &mut Self, _, cx| {
                        if let Some(plan) = this.asking.take() {
                            this.run(plan, cx);
                        }
                    },
                    |this, _| this.asking = None,
                )
            }));
        match &self.result {
            Load::Idle => form,
            Load::Loading => form.child(kit::loading()),
            Load::Error(error) => form.child(kit::error_block(error)),
            Load::Ready(0) => form.child(ui::note(localization::text(
                "workbench.pg_cockpit.search.nothing",
            ))),
            Load::Ready(_) => form
                .when(key_hidden, |form| {
                    form.child(ui::note(localization::format(
                        "workbench.pg_cockpit.search.key_masked",
                        &[("mask", MASKED)],
                    )))
                })
                .children(ui::grid_view(&self.grid, 300.0)),
        }
    }
}

#[cfg(test)]
mod tests {
    use gpui::TestAppContext;

    use super::super::test_support;
    use super::*;
    use crate::connection::ConnectionStore;

    fn planned() -> Planned {
        Planned {
            sql: "SELECT 1".to_string(),
            hybrid: false,
            label: None,
            passes: 0,
        }
    }

    fn pane(
        cx: &mut TestAppContext,
        target: Target,
    ) -> (gpui::WindowHandle<gpui_component::Root>, Entity<SearchPane>) {
        test_support::mount(cx, move |window, cx| {
            let hidden = Hidden::load(&target.profile);
            let indexes = Arc::default();
            SearchPane::new(target, test_support::column(), indexes, hidden, window, cx)
        })
    }

    #[gpui::test]
    fn a_random_row_ends_the_search_that_still_runs(cx: &mut TestAppContext) {
        let (window, pane) = pane(cx, test_support::silent_target());
        window
            .update(cx, |_, window, cx| {
                pane.update(cx, |pane, cx| {
                    pane.run(planned(), cx);
                    assert!(pane.result.is_loading());
                    pane.random_row(window, cx);
                    assert!(!pane.result.is_loading(), "Search can be clicked again");
                })
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_column_masked_while_the_page_is_open_is_not_searched(cx: &mut TestAppContext) {
        let target = test_support::silent_target();
        let mut profile = target.profile.clone();
        let (window, pane) = pane(cx, target);
        profile.masking.include = vec![test_support::mask("embedding")];
        let id = profile.id.0;
        ConnectionStore::global().change_in_memory(id, Some(profile));
        window
            .update(cx, |_, _, cx| {
                pane.update(cx, |pane, cx| {
                    pane.run(planned(), cx);
                    assert!(!pane.result.is_loading() && pane._work.is_none());
                })
            })
            .unwrap();
        ConnectionStore::global().change_in_memory(id, None);
    }
}
