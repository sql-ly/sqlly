//! SQL over collections, on copies.
//!
//! No store runs this SQL. The first documents of each chosen collection are
//! copied, masked, into a table on this computer, and the query runs there.
//! Every table says how many documents it holds and whether that is all.

use gpui_component::input::{Textarea, TextareaState};
use sqlly_services::local_analytics::NotebookWorkspace;
use sqlly_services::tool_read::ReadError;

use super::backend::EXTRACT_CAP;
use super::model::relation_name;
use super::*;

pub(super) struct LocalSql {
    workspace: Option<NotebookWorkspace>,
    tables: Vec<Table>,
    copying: Load<()>,
    copy_job: Option<CancelOnDrop>,
    text: Entity<TextareaState>,
    result: Load<Answer>,
    result_job: Option<CancelOnDrop>,
}

struct Table {
    relation: String,
    source: String,
    rows: u64,
    more: bool,
}

struct Answer {
    rows: usize,
    truncated: bool,
    /// Some table the query could read is not the whole collection.
    partial: bool,
    grid: Grid,
}

impl LocalSql {
    pub(super) fn new(window: &mut Window, cx: &mut Context<DocumentsView>) -> Self {
        let text = cx.new(|cx| {
            TextareaState::new(window, cx).placeholder(localization::input_placeholder(
                window,
                cx,
                "workbench.documents.sql_placeholder",
            ))
        });
        Self {
            workspace: None,
            tables: Vec::new(),
            copying: Load::Idle,
            copy_job: None,
            text,
            result: Load::Idle,
            result_job: None,
        }
    }
}

impl DocumentsView {
    fn copy_collection(&mut self, cx: &mut Context<Self>) {
        let (Some(store), Some(collection), Some(profile), Some(mask)) = (
            self.store.clone(),
            self.collection.clone(),
            self.profile.clone(),
            self.mask.clone(),
        ) else {
            return;
        };
        let cap = self.within_limit(EXTRACT_CAP);
        let statement = match self.statement(cap + 1, cx) {
            Ok(Some(statement)) => statement,
            Ok(None) => {
                self.sql.copying = Load::Error(ReadError::Failed(localization::text(
                    "workbench.documents.fields_need_request",
                )));
                cx.notify();
                return;
            }
            Err(message) => {
                self.sql.copying = Load::Error(ReadError::Failed(message));
                cx.notify();
                return;
            }
        };
        let taken: Vec<String> = self.sql.tables.iter().map(|t| t.relation.clone()).collect();
        let relation = relation_name(&collection.name, &taken);
        let source = self.target();
        let Some(request) = self.request(&statement, false) else {
            return;
        };
        let open = self.sql.workspace.clone();
        let name = relation.clone();
        self.sql.copying = Load::Loading;
        self.sql.copy_job = Some(self.on_store(
            cx,
            move |cancel| async move {
                let database = request.database.clone();
                let read = backend::many(store, database, statement.clone(), cap, cancel);
                let (documents, more) = backend::recorded(request, backend::of_many, read)
                    .await
                    .map_err(|error| match error {
                        Failure::Read(error) => mask.error(&statement, error),
                        other => other,
                    })?;
                if documents.is_empty() {
                    return Err(Failure::NoDocuments { more });
                }
                let workspace = match open {
                    Some(workspace) => workspace,
                    None => backend::workspace().await?,
                };
                let rows = backend::extract(
                    workspace.clone(),
                    name,
                    profile,
                    documents,
                    more,
                    mask,
                    collection.name,
                )
                .await?;
                Ok((workspace, rows, more))
            },
            move |this: &mut Self, result, _| {
                this.sql.copying = match result {
                    Ok((workspace, rows, more)) => {
                        this.sql.workspace = Some(workspace);
                        this.sql.tables.push(Table {
                            relation,
                            source,
                            rows,
                            more,
                        });
                        Load::Ready(())
                    }
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    fn run_local_sql(&mut self, cx: &mut Context<Self>) {
        let Some(workspace) = self.sql.workspace.clone() else {
            return;
        };
        let sql = self.sql.text.read(cx).value().to_string();
        if sql.trim().is_empty() {
            return;
        }
        let partial = self.sql.tables.iter().any(|table| table.more);
        self.sql.result = Load::Loading;
        self.sql.result_job = Some(task(
            cx,
            move |cancel| backend::local_query(workspace, sql, kit::ROW_CAP, cancel),
            move |this: &mut Self, result, cx| {
                this.sql.result = match result {
                    Ok(table) => Load::Ready(Answer {
                        rows: table.rows.len(),
                        truncated: table.truncated,
                        partial,
                        grid: grid_of(&table, cx),
                    }),
                    Err(error) => Load::Error(error),
                };
            },
        ));
        cx.notify();
    }

    pub(super) fn render_sql(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let s = Theme::scaled;
        let sql = &self.sql;
        let cap = self.within_limit(EXTRACT_CAP).to_string();
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(s(10.0)))
            .child(dim(localization::format(
                "workbench.documents.sql_hint",
                &[("cap", cap.as_str())],
            )))
            .child(
                controls().child(
                    Button::new("documents-sql-copy")
                        .label(localization::text("workbench.documents.sql_copy_button"))
                        .small()
                        .loading(sql.copying.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.copy_collection(cx))),
                ),
            );
        if let Load::Error(error) = &sql.copying {
            body = body.child(kit::error_block(error));
        }
        body = body.children(sql.tables.iter().map(|table| {
            let rows = table.rows.to_string();
            let named = [
                ("table", table.relation.as_str()),
                ("collection", table.source.as_str()),
                ("count", rows.as_str()),
            ];
            if table.more {
                warning(localization::format(
                    "workbench.documents.sql_table_partial",
                    &named,
                ))
            } else {
                div().child(localization::format(
                    "workbench.documents.sql_table_all",
                    &named,
                ))
            }
        }));
        if sql.tables.is_empty() {
            return body.into_any_element();
        }
        body = body
            .child(code(120.0, Textarea::new(&sql.text).h_full()))
            .child(
                controls().child(
                    Button::new("documents-sql-run")
                        .label(localization::text("workbench.documents.sql_run_button"))
                        .primary()
                        .small()
                        .loading(sql.result.is_loading())
                        .on_click(cx.listener(|this, _, _, cx| this.run_local_sql(cx))),
                ),
            );
        match &sql.result {
            Load::Idle => body,
            Load::Loading => body.child(kit::loading()),
            Load::Error(error) => body.child(kit::error_block(error)),
            Load::Ready(answer) => {
                let rows = answer.rows.to_string();
                let named = [("count", rows.as_str())];
                let count = if answer.truncated {
                    localization::format("workbench.documents.sql_rows_cut", &named)
                } else {
                    localization::format("workbench.documents.sql_rows", &named)
                };
                body.child(dim(count))
                    .when(answer.partial, |d| {
                        d.child(warning(localization::text(
                            "workbench.documents.sql_partial_note",
                        )))
                    })
                    .children(answer.grid.clone().map(|grid| grid_frame(320.0, grid)))
            }
        }
        .into_any_element()
    }
}
