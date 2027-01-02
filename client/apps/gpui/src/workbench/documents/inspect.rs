//! Fields found in a sample, indexes, and how a statement runs.

use gpui_component::input::{Input, InputState};
use serde_json::Value;
use sqlly_lang::docstore::mongo::build;
use sqlly_lang::docstore::mongo::plan::{PlanSummary, summarize};
use sqlly_lang::docstore::schema::{self, Schema};
use sqlly_services::tool_read::ReadError;

use super::browse::Asked;
use super::model::{Index, index_table, indexes, read_ratio, schema_table};
use super::*;
use crate::app::production_rules::is_production;
use crate::structured_data_viewer::StructuredDataViewer;
use crate::tool_dialog::selected_source_row;

/// Documents a sample asks for.
const SAMPLE: usize = 1_000;
/// Documents an explained find would return.
const EXPLAIN_LIMIT: usize = 50;

pub(super) struct Inspect {
    schema: Load<Sampled>,
    schema_job: Option<CancelOnDrop>,
    indexes: Load<Indexes>,
    indexes_job: Option<CancelOnDrop>,
    keys: Entity<InputState>,
    options: Entity<InputState>,
    notice: Option<String>,
    plan: Load<Plan>,
    plan_job: Option<CancelOnDrop>,
    /// What the plan on the page is of.
    statement: String,
    viewer: Option<Entity<StructuredDataViewer>>,
}

struct Sampled {
    schema: Schema,
    /// The store picked the documents at random; otherwise they are the
    /// first ones it gave.
    random: bool,
    /// The store had more to read.
    more: bool,
    grid: Grid,
}

struct Indexes {
    list: Vec<Index>,
    grid: Grid,
    /// The counts could not be read; the list still could.
    usage_error: Option<ReadError>,
}

struct Plan {
    summary: Option<PlanSummary>,
    /// It was run, not only planned.
    ran: bool,
    reply: String,
}

impl Inspect {
    pub(super) fn new(window: &mut Window, cx: &mut Context<DocumentsView>) -> Self {
        let keys = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.index_keys_placeholder",
            ))
        });
        let options = cx.new(|cx| {
            InputState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.index_options_placeholder",
            ))
        });
        Self {
            schema: Load::Idle,
            schema_job: None,
            indexes: Load::Idle,
            indexes_job: None,
            keys,
            options,
            notice: None,
            plan: Load::Idle,
            plan_job: None,
            statement: String::new(),
            viewer: None,
        }
    }

    pub(super) fn clear(&mut self) {
        self.schema = Load::Idle;
        self.schema_job = None;
        self.indexes = Load::Idle;
        self.indexes_job = None;
        self.notice = None;
        self.plan = Load::Idle;
        self.plan_job = None;
        self.statement.clear();
        self.viewer = None;
    }
}

impl DocumentsView {
    fn sample_fields(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(collection)) = (self.store.clone(), &self.collection) else {
            return;
        };
        let random = self.is_mongo();
        let statement = if random {
            build::sample(&collection.name, SAMPLE)
        } else {
            match self.statement(SAMPLE, cx) {
                Ok(Some(statement)) => statement,
                Ok(None) => {
                    self.inspect.schema = Load::Error(ReadError::Failed(localization::text(
                        "workbench.documents.fields_need_request",
                    )));
                    cx.notify();
                    return;
                }
                Err(message) => {
                    self.inspect.schema = Load::Error(ReadError::Failed(message));
                    cx.notify();
                    return;
                }
            }
        };
        let Some(request) = self.request(&statement, false) else {
            return;
        };
        self.inspect.schema = Load::Loading;
        self.inspect.schema_job = Some(self.on_store(
            cx,
            move |cancel| async move {
                let database = request.database.clone();
                let read = backend::many(store, database, statement, SAMPLE, cancel);
                let (documents, more) = backend::recorded(request, backend::of_many, read).await?;
                Ok((schema::describe(&documents), more))
            },
            move |this: &mut Self, result, cx| {
                this.inspect.schema = match result {
                    Ok((schema, more)) => {
                        let headings = [
                            localization::text("workbench.documents.column_field"),
                            localization::text("workbench.documents.column_share"),
                            localization::text("workbench.documents.column_documents"),
                            localization::text("workbench.documents.column_types"),
                        ];
                        let grid = grid_of(&schema_table(&schema, headings), cx);
                        Load::Ready(Sampled {
                            schema,
                            random,
                            more,
                            grid,
                        })
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    pub(super) fn render_fields(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut body = section().child(
            controls()
                .child(
                    Button::new("documents-sample")
                        .label(localization::text("workbench.documents.sample_button"))
                        .primary()
                        .small()
                        .loading(self.inspect.schema.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.sample_fields(cx))),
                )
                .child(dim(localization::text("workbench.documents.sample_hint"))),
        );
        body = match &self.inspect.schema {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(found) if found.schema.documents == 0 && found.more => body.child(warning(
                localization::text("workbench.documents.none_so_far"),
            )),
            Load::Ready(found) if found.schema.documents == 0 => body.child(no_documents()),
            Load::Ready(found) => {
                let count = found.schema.documents.to_string();
                let named = [("count", count.as_str())];
                let note = if found.random {
                    localization::format("workbench.documents.sample_random_note", &named)
                } else {
                    localization::format("workbench.documents.sample_first_note", &named)
                };
                body.child(warning(note))
                    .when(found.schema.cut, |d| {
                        d.child(warning(localization::text(
                            "workbench.documents.sample_cut_note",
                        )))
                    })
                    .children(found.grid.clone().map(|grid| grid_frame(460.0, grid)))
            }
        };
        body.into_any_element()
    }

    fn read_indexes(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(collection)) = (self.store.clone(), &self.collection) else {
            return;
        };
        let (list, usage) = (
            build::indexes(&collection.name),
            build::index_use(&collection.name),
        );
        let database = self.database.clone();
        self.inspect.notice = None;
        self.inspect.indexes = Load::Loading;
        self.inspect.indexes_job = Some(self.on_store(
            cx,
            move |cancel| async move {
                let (found, _) =
                    backend::many(store.clone(), database.clone(), list, 500, cancel.clone())
                        .await?;
                // Counting uses needs a privilege that reading does not.
                let usage = backend::many(store, database, usage, 5_000, cancel).await;
                Ok((found, usage))
            },
            |this: &mut Self, result, cx| {
                this.inspect.indexes = match result {
                    Ok((found, usage)) => {
                        let (usage, usage_error) = match usage {
                            Ok((usage, _)) => (usage, None),
                            Err(error) => (Vec::new(), Some(error)),
                        };
                        let list = indexes(&found, &usage);
                        let headings = [
                            localization::text("workbench.documents.column_index"),
                            localization::text("workbench.documents.column_keys"),
                            localization::text("workbench.documents.column_options"),
                            localization::text("workbench.documents.column_uses"),
                            localization::text("workbench.documents.column_since"),
                        ];
                        let grid = grid_of(&index_table(&list, headings), cx);
                        Load::Ready(Indexes {
                            list,
                            grid,
                            usage_error,
                        })
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    fn script_new_index(&mut self, cx: &mut Context<Self>) {
        let Some(collection) = &self.collection else {
            return;
        };
        let built = build::create_index(
            &collection.name,
            &self.inspect.keys.read(cx).value(),
            &self.inspect.options.read(cx).value(),
        );
        match built {
            Ok(statement) => {
                self.inspect.notice = None;
                self.to_query_tab(&statement, cx);
            }
            Err(message) => self.inspect.notice = Some(message),
        }
        cx.notify();
    }

    fn script_drop_index(&mut self, cx: &mut Context<Self>) {
        let (Some(collection), Load::Ready(found)) = (&self.collection, &self.inspect.indexes)
        else {
            return;
        };
        let chosen = found
            .grid
            .as_ref()
            .and_then(|grid| selected_source_row(grid, cx))
            .and_then(|row| found.list.get(row));
        let notice = match chosen {
            None => Some(localization::text("workbench.documents.index_select_first")),
            Some(index) if index.name == "_id_" => {
                Some(localization::text("workbench.documents.index_id_stays"))
            }
            Some(index) => {
                self.to_query_tab(&build::drop_index(&collection.name, &index.name), cx);
                None
            }
        };
        self.inspect.notice = notice;
        cx.notify();
    }

    pub(super) fn render_indexes(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let body = section().child(
            controls()
                .child(
                    Button::new("documents-indexes")
                        .label(localization::text("workbench.documents.indexes_button"))
                        .primary()
                        .small()
                        .loading(self.inspect.indexes.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.read_indexes(cx))),
                )
                .child(
                    Button::new("documents-index-drop")
                        .label(localization::text("workbench.documents.index_drop_button"))
                        .small()
                        .disabled(self.inspect.indexes.ready().is_none())
                        .on_click(cx.listener(|this, _, _, cx| this.script_drop_index(cx))),
                ),
        );
        let body = match &self.inspect.indexes {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(found) => body
                .children(found.usage_error.as_ref().map(|error| {
                    warning(localization::format(
                        "workbench.documents.index_use_failed",
                        &[("error", error.to_string())],
                    ))
                }))
                .children(found.grid.clone().map(|grid| grid_frame(260.0, grid)))
                .child(dim(localization::text(
                    "workbench.documents.index_use_note",
                ))),
        };
        body.child(
            controls()
                .items_end()
                .child(field(
                    localization::text("workbench.documents.index_keys_label"),
                    Input::new(&self.inspect.keys),
                ))
                .child(field(
                    localization::text("workbench.documents.index_options_label"),
                    Input::new(&self.inspect.options),
                ))
                .child(
                    Button::new("documents-index-create")
                        .label(localization::text(
                            "workbench.documents.index_create_button",
                        ))
                        .small()
                        .on_click(cx.listener(|this, _, _, cx| this.script_new_index(cx))),
                ),
        )
        .children(self.inspect.notice.clone().map(warning))
        .into_any_element()
    }

    /// Ask for the plan of `statement`. `run` also runs it, to measure.
    pub(super) fn explain(&mut self, statement: String, run: bool, cx: &mut Context<Self>) {
        let Some(store) = self.store.clone() else {
            return;
        };
        let verbosity = if run {
            "executionStats"
        } else {
            "queryPlanner"
        };
        let asked = build::explain(&statement, verbosity);
        let Some(request) = self.request(&asked, false) else {
            return;
        };
        let hidden = self
            .mask
            .as_ref()
            .is_none_or(|mask| mask.named_by(&statement));
        self.inspect.statement = statement;
        self.inspect.viewer = None;
        self.inspect.plan = Load::Loading;
        self.inspect.plan_job = Some(self.on_store(
            cx,
            move |cancel| async move {
                let database = request.database.clone();
                let read = backend::page(store, database, asked, None, 1, cancel);
                let page = backend::recorded(request, backend::on_page, read)
                    .await
                    .map_err(|error| match error {
                        Failure::Read(ReadError::Failed(_)) if hidden => Failure::Hidden,
                        other => other,
                    })?;
                let reply = page.documents.into_iter().next().unwrap_or(Value::Null);
                // A measured run that failed says why inside the plan.
                if hidden && reply.to_string().contains("\"errorMessage\"") {
                    return Err(Failure::Hidden);
                }
                Ok(Plan {
                    summary: summarize(&reply),
                    ran: run,
                    reply: reply.to_string(),
                })
            },
            |this: &mut Self, result, _| {
                this.inspect.plan = match result {
                    Ok(plan) => Load::Ready(plan),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    /// Explain the pipeline already on the page again, or else the find of
    /// the Documents section.
    fn explain_current(&mut self, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let pipeline = self.inspect.statement.contains(".aggregate(");
        let statement = if pipeline {
            Ok(Some(self.inspect.statement.clone()))
        } else {
            self.statement(EXPLAIN_LIMIT, cx)
        };
        match statement {
            Ok(Some(statement)) if run => self.offer_run(statement, window, cx),
            Ok(Some(statement)) => self.explain(statement, false, cx),
            Ok(None) => {}
            Err(message) => {
                self.inspect.plan = Load::Error(ReadError::Failed(message));
                cx.notify();
            }
        }
    }

    /// Measuring runs the statement, which production is asked about first.
    fn offer_run(&mut self, statement: String, window: &mut Window, cx: &mut Context<Self>) {
        let request = self.request(&statement, false);
        let Some(asked) = request.and_then(|request| self.asked_for(request)) else {
            return;
        };
        if !is_production(&asked.request.profile) {
            self.explain(statement, true, cx);
            return;
        }
        let question = localization::format(
            "workbench.documents.confirm_measure_question",
            &[("connection", asked.request.profile.name.as_str())],
        );
        let words = [
            localization::text("workbench.documents.confirm_measure_title"),
            question,
            localization::text("workbench.documents.confirm_measure_button"),
        ];
        Self::confirm(words, asked, window, cx, |this, asked, cx| {
            this.run_agreed(asked, cx);
        });
    }

    fn run_agreed(&mut self, asked: Asked, cx: &mut Context<Self>) {
        if let Some(why) = self.moved_on(&asked) {
            self.inspect.plan = Load::Error(ReadError::Failed(why));
            cx.notify();
            return;
        }
        self.explain(asked.request.statement, true, cx);
    }

    pub(super) fn render_explain(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        if self.inspect.viewer.is_none()
            && let Load::Ready(plan) = &self.inspect.plan
        {
            let (title, text) = (self.target(), plan.reply.clone());
            self.inspect.viewer =
                Some(cx.new(|cx| StructuredDataViewer::new(&title, &text, window, cx).embedded()));
        }
        let loading = self.inspect.plan.is_loading();
        let body = section()
            .child(
                controls()
                    .child(
                        Button::new("documents-explain")
                            .label(localization::text("workbench.documents.explain_button"))
                            .primary()
                            .small()
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.explain_current(false, window, cx);
                            })),
                    )
                    .child(
                        Button::new("documents-explain-run")
                            .label(localization::text("workbench.documents.explain_run_button"))
                            .small()
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.explain_current(true, window, cx);
                            })),
                    )
                    .child(
                        Button::new("documents-explain-find")
                            .label(localization::text(
                                "workbench.documents.explain_find_button",
                            ))
                            .ghost()
                            .small()
                            .disabled(loading || !self.inspect.statement.contains(".aggregate("))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.inspect.statement.clear();
                                this.explain_current(false, window, cx);
                            })),
                    ),
            )
            .child(dim(localization::text("workbench.documents.explain_hint")))
            .when(!self.inspect.statement.is_empty(), |d| {
                d.child(
                    div()
                        .font_family(Theme::editor_font_family())
                        .text_size(px(Theme::font_size_ratio(0.85)))
                        .child(self.inspect.statement.clone()),
                )
            });
        match &self.inspect.plan {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(plan) => body.child(render_plan(plan)).children(
                self.inspect
                    .viewer
                    .clone()
                    .map(|viewer| grid_frame(380.0, viewer)),
            ),
        }
        .into_any_element()
    }
}

fn section() -> Div {
    div().flex().flex_col().gap(px(Theme::scaled(10.0)))
}

fn render_plan(plan: &Plan) -> AnyElement {
    let Some(summary) = &plan.summary else {
        return dim(localization::text("workbench.documents.plan_unknown")).into_any_element();
    };
    let number = |value: Option<u64>| value.map(|n| n.to_string());
    let index = if summary.indexes.is_empty() {
        localization::text("workbench.documents.plan_no_index")
    } else {
        summary.indexes.join(", ")
    };
    let mut row = kit::card_row()
        .child(kit::card(
            localization::text("workbench.documents.plan_steps"),
            summary.stages.join(" ← "),
            None,
            None,
        ))
        .child(kit::card(
            localization::text("workbench.documents.plan_index"),
            index,
            None,
            summary.scans_collection.then(Theme::warning),
        ));
    for (label, value) in [
        (
            localization::text("workbench.documents.plan_returned"),
            number(summary.returned),
        ),
        (
            localization::text("workbench.documents.plan_documents_read"),
            number(summary.documents_examined),
        ),
        (
            localization::text("workbench.documents.plan_keys_read"),
            number(summary.keys_examined),
        ),
        (
            localization::text("workbench.documents.plan_milliseconds"),
            number(summary.milliseconds),
        ),
    ] {
        if let Some(value) = value {
            row = row.child(kit::card(label, value, None, None));
        }
    }
    section()
        .child(row)
        .when(summary.scans_collection, |d| {
            d.child(warning(localization::text(
                "workbench.documents.plan_scans",
            )))
        })
        .children(read_ratio(summary).filter(|r| *r >= 10.0).map(|ratio| {
            let ratio = format!("{ratio:.0}");
            warning(localization::format(
                "workbench.documents.plan_ratio",
                &[("ratio", ratio.as_str())],
            ))
        }))
        .when(!plan.ran, |d| {
            d.child(dim(localization::text("workbench.documents.plan_not_run")))
        })
        .into_any_element()
}
