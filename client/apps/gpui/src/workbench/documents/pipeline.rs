//! The aggregation builder: stages in order, each with a look at what comes
//! out of it.

use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState, Textarea, TextareaState};
use sqlly_lang::docstore::mongo::build::{self, Stage};
use sqlly_services::tool_read::ReadError;

use super::model::tool_table;
use super::*;

/// Documents a preview shows.
const PREVIEW: usize = 10;

/// Stages offered with a body to start from. Any other can be typed.
const STARTERS: [(&str, &str); 7] = [
    ("$match", "{ }"),
    ("$group", "{ _id: \"$field\", count: { $sum: 1 } }"),
    ("$project", "{ field: 1 }"),
    ("$sort", "{ field: -1 }"),
    ("$limit", "100"),
    ("$unwind", "\"$field\""),
    (
        "$lookup",
        "{ from: \"other\", localField: \"other_id\", foreignField: \"_id\", as: \"other\" }",
    ),
];

#[derive(Default)]
pub(super) struct Pipeline {
    stages: Vec<Row>,
    /// Rows keep their element ids when others move.
    last_id: usize,
    notice: Option<String>,
}

struct Row {
    id: usize,
    operator: Entity<InputState>,
    body: Entity<TextareaState>,
    enabled: bool,
    preview: Load<Preview>,
    job: Option<CancelOnDrop>,
}

struct Preview {
    documents: usize,
    /// The pipeline names a hidden field, so none of its values are shown.
    hidden: bool,
    grid: Grid,
}

impl Pipeline {
    pub(super) fn clear_previews(&mut self) {
        for row in &mut self.stages {
            row.preview = Load::Idle;
            row.job = None;
        }
        self.notice = None;
    }

    fn add(&mut self, stage: Stage, window: &mut Window, cx: &mut Context<DocumentsView>) {
        self.last_id += 1;
        let operator =
            cx.new(|cx| InputState::new(window, cx).default_value(stage.operator.clone()));
        let body = cx.new(|cx| {
            let mut state = TextareaState::new(window, cx);
            state.set_value(stage.body.clone(), window, cx);
            state
        });
        self.stages.push(Row {
            id: self.last_id,
            operator,
            body,
            enabled: stage.enabled,
            preview: Load::Idle,
            job: None,
        });
    }

    fn typed(&self, cx: &App) -> Vec<Stage> {
        self.stages
            .iter()
            .map(|row| Stage {
                operator: row.operator.read(cx).value().to_string(),
                body: row.body.read(cx).value().to_string(),
                enabled: row.enabled,
            })
            .collect()
    }
}

fn stage_error((at, message): (usize, String)) -> String {
    let number = (at + 1).to_string();
    localization::format(
        "workbench.documents.stage_error",
        &[("number", number.as_str()), ("error", message.as_str())],
    )
}

impl DocumentsView {
    fn preview_stage(&mut self, at: usize, cx: &mut Context<Self>) {
        let (Some(store), Some(collection)) = (self.store.clone(), &self.collection) else {
            return;
        };
        let stages = match build::pipeline(&self.pipeline.typed(cx), at) {
            Ok(stages) => stages,
            Err(error) => {
                let message = stage_error(error);
                if let Some(row) = self.pipeline.stages.get_mut(at) {
                    row.job = None;
                    row.preview = Load::Error(ReadError::Failed(message));
                }
                cx.notify();
                return;
            }
        };
        let statement = build::aggregate(&collection.name, &stages, Some(PREVIEW));
        let hidden = self.mask.as_ref().is_none_or(|mask| {
            mask.named_in(&serde_json::Value::Array(stages), Some(&collection.name))
        });
        let Some(request) = self.request(&statement, false) else {
            return;
        };
        let limit = self.within_limit(PREVIEW);
        let Some(id) = self.pipeline.stages.get(at).map(|row| row.id) else {
            return;
        };
        let job = self.on_store(
            cx,
            move |cancel| {
                let database = request.database.clone();
                let read = backend::page(store, database, statement, None, limit, cancel);
                backend::recorded(request, backend::on_page, read)
            },
            move |this: &mut Self, result, cx| {
                let shown = match result {
                    Ok(page) => {
                        let grid = match &this.mask {
                            // A field may come from any collection of a $lookup.
                            Some(mask) if !hidden => {
                                let table = mask.rows(&page.documents, None);
                                grid_of(&tool_table(table, false), cx)
                            }
                            _ => None,
                        };
                        Load::Ready(Preview {
                            documents: page.documents.len(),
                            hidden,
                            grid,
                        })
                    }
                    // The server may quote the value it could not use.
                    Err(ReadError::Failed(_)) if hidden => Load::Error(Failure::Hidden.worded()),
                    Err(error) => Load::Error(error),
                };
                // The row may have moved meanwhile.
                if let Some(row) = this.pipeline.stages.iter_mut().find(|row| row.id == id) {
                    row.preview = shown;
                }
            },
        );
        if let Some(row) = self.pipeline.stages.get_mut(at) {
            row.preview = Load::Loading;
            row.job = Some(job);
        }
        cx.notify();
    }

    /// The whole pipeline as a statement, or why there is none.
    fn whole_pipeline(&self, cx: &App) -> Result<String, String> {
        let name = self
            .collection
            .as_ref()
            .map(|c| c.name.clone())
            .unwrap_or_default();
        build::pipeline(&self.pipeline.typed(cx), usize::MAX)
            .map(|stages| build::aggregate(&name, &stages, None))
            .map_err(stage_error)
    }

    fn paste_pipeline(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = cx
            .read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default();
        let Some((_, stages)) = build::stages_of(text.trim()) else {
            self.pipeline.notice = Some(localization::text(
                "workbench.documents.clipboard_not_pipeline",
            ));
            cx.notify();
            return;
        };
        self.pipeline.stages.clear();
        self.pipeline.notice = None;
        for stage in stages {
            self.pipeline.add(stage, window, cx);
        }
        cx.notify();
    }

    pub(super) fn render_pipeline(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let mut starters = controls().child(dim(localization::text(
            "workbench.documents.add_stage_label",
        )));
        for (operator, body) in STARTERS {
            starters = starters.child(Button::new(operator).label(operator).small().on_click(
                cx.listener(move |this, _, window, cx| {
                    let stage = Stage {
                        operator: operator.to_string(),
                        body: body.to_string(),
                        enabled: true,
                    };
                    this.pipeline.add(stage, window, cx);
                    cx.notify();
                }),
            ));
        }
        let empty = self.pipeline.stages.is_empty();
        let whole = controls()
            .child(
                Button::new("documents-pipeline-tab")
                    .label(localization::text(
                        "workbench.documents.pipeline_to_tab_button",
                    ))
                    .small()
                    .disabled(empty)
                    .on_click(cx.listener(|this, _, _, cx| {
                        match this.whole_pipeline(cx) {
                            Ok(statement) => {
                                this.pipeline.notice = None;
                                this.to_query_tab(&statement, cx);
                            }
                            Err(message) => this.pipeline.notice = Some(message),
                        }
                        cx.notify();
                    })),
            )
            .child(
                Button::new("documents-pipeline-explain")
                    .label(localization::text(
                        "workbench.documents.pipeline_explain_button",
                    ))
                    .small()
                    .disabled(empty)
                    .on_click(cx.listener(|this, _, _, cx| match this.whole_pipeline(cx) {
                        Ok(statement) => {
                            this.pipeline.notice = None;
                            this.section = Section::Explain;
                            this.explain(statement, false, cx);
                        }
                        Err(message) => {
                            this.pipeline.notice = Some(message);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new("documents-pipeline-paste")
                    .label(localization::text(
                        "workbench.documents.pipeline_paste_button",
                    ))
                    .tooltip(localization::text(
                        "workbench.documents.pipeline_paste_tooltip",
                    ))
                    .small()
                    .on_click(cx.listener(|this, _, window, cx| this.paste_pipeline(window, cx))),
            );
        let rows: Vec<AnyElement> = (0..self.pipeline.stages.len())
            .map(|at| self.render_stage(at, cx))
            .collect();
        div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(starters)
            .child(whole)
            .children(self.pipeline.notice.clone().map(warning))
            .when(empty, |d| {
                d.child(dim(localization::text(
                    "workbench.documents.pipeline_empty",
                )))
            })
            .children(rows)
            .into_any_element()
    }

    fn render_stage(&self, at: usize, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let row = &self.pipeline.stages[at];
        let last = at + 1 == self.pipeline.stages.len();
        let view = cx.entity().downgrade();
        let number = (at + 1).to_string();
        let head = controls()
            .child(
                Checkbox::new(("documents-stage-on", row.id))
                    .label(localization::format(
                        "workbench.documents.stage_number",
                        &[("number", number.as_str())],
                    ))
                    .checked(row.enabled)
                    .on_click(move |on: &bool, _window, app| {
                        let on = *on;
                        let _ = view.update(app, |this, cx| {
                            if let Some(row) = this.pipeline.stages.get_mut(at) {
                                row.enabled = on;
                            }
                            cx.notify();
                        });
                    }),
            )
            .child(div().w(px(s(170.0))).child(Input::new(&row.operator)))
            .child(
                Button::new(("documents-stage-preview", row.id))
                    .label(localization::text("workbench.documents.preview_button"))
                    .small()
                    .disabled(!row.enabled)
                    .loading(row.preview.is_loading())
                    .on_click(cx.listener(move |this, _, _, cx| this.preview_stage(at, cx))),
            )
            .child(
                Button::new(("documents-stage-up", row.id))
                    .label(localization::text("workbench.documents.stage_up_button"))
                    .ghost()
                    .small()
                    .disabled(at == 0)
                    .on_click(cx.listener(move |this, _, _, cx| this.swap_stages(at, at - 1, cx))),
            )
            .child(
                Button::new(("documents-stage-down", row.id))
                    .label(localization::text("workbench.documents.stage_down_button"))
                    .ghost()
                    .small()
                    .disabled(last)
                    .on_click(cx.listener(move |this, _, _, cx| this.swap_stages(at, at + 1, cx))),
            )
            .child(
                Button::new(("documents-stage-remove", row.id))
                    .label(localization::text(
                        "workbench.documents.stage_remove_button",
                    ))
                    .ghost()
                    .small()
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if at < this.pipeline.stages.len() {
                            this.pipeline.stages.remove(at);
                            this.pipeline.clear_previews();
                        }
                        cx.notify();
                    })),
            );
        let preview = match &row.preview {
            Load::Idle => None,
            Load::Loading => Some(kit::loading()),
            Load::Error(error) => Some(kit::error_block(error)),
            Load::Ready(preview) if preview.hidden => Some(
                warning(localization::text("workbench.documents.preview_hidden"))
                    .into_any_element(),
            ),
            Load::Ready(preview) if preview.documents == 0 => Some(
                dim(localization::text("workbench.documents.preview_empty")).into_any_element(),
            ),
            Load::Ready(preview) => {
                let count = preview.documents.to_string();
                let note = localization::format(
                    "workbench.documents.preview_note",
                    &[("count", count.as_str())],
                );
                Some(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(s(4.0)))
                        .child(dim(note))
                        .children(preview.grid.clone().map(|grid| grid_frame(200.0, grid)))
                        .into_any_element(),
                )
            }
        };
        div()
            .p(px(s(8.0)))
            .rounded(px(s(6.0)))
            .border_1()
            .border_color(Theme::border())
            .flex()
            .flex_col()
            .gap(px(s(6.0)))
            .child(head)
            .child(code(96.0, Textarea::new(&row.body).h_full()))
            .children(preview)
            .into_any_element()
    }

    fn swap_stages(&mut self, a: usize, b: usize, cx: &mut Context<Self>) {
        if a.max(b) < self.pipeline.stages.len() {
            self.pipeline.stages.swap(a, b);
            // What comes out of each stage is different now.
            self.pipeline.clear_previews();
        }
        cx.notify();
    }
}
