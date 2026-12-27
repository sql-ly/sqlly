use sqlly_lang::sqlmodel::DatabaseType;
use sqlly_ssrs::impact::{Lookup, dependents_query};
use sqlly_ssrs::sqlrefs::ObjectName;

use super::*;
use crate::report_servers::{ReportServersEvent, ReportServersView, TextRows};

/// Rows these questions may have. A server has thousands at most, and an
/// answer that was cut off would call the missing ones unused.
const ROW_CAP: usize = 100_000;

/// The first result set as text, `None` for NULL.
fn text_rows(outcome: crate::tool_dialog::ToolQueryOutcome) -> Result<TextRows, String> {
    if let Some(error) = outcome.error {
        return Err(error);
    }
    let first = outcome.sets.into_iter().next();
    if first.as_ref().is_some_and(|set| set.rows.len() >= ROW_CAP) {
        return Err(crate::localization::format(
            "report_servers.notices.cut_off",
            &[("count", crate::localization::count(ROW_CAP))],
        ));
    }
    Ok(first
        .map(|set| {
            set.rows
                .iter()
                .map(|row| {
                    row.iter()
                        .map(|cell| match cell {
                            sqlly_core::CellValue::Null => None,
                            sqlly_core::CellValue::Bool(v) => Some(v.to_string()),
                            sqlly_core::CellValue::I64(v) => Some(v.to_string()),
                            sqlly_core::CellValue::F64(v) => Some(v.to_string()),
                            sqlly_core::CellValue::String(v) => Some(v.clone()),
                            sqlly_core::CellValue::Bytes(_) => None,
                        })
                        .collect()
                })
                .collect()
        })
        .unwrap_or_default())
}

impl AppView {
    pub(super) fn handle_report_servers(
        &mut self,
        _action: &ReportServers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_report_servers_tab(window, cx);
    }

    /// Opens (or focuses) the single Report Servers tab. It has its own saved
    /// servers and uses a database connection only to read the execution log.
    pub(super) fn open_report_servers_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(existing) = self.tabs.iter().position(|t| t.report_servers.is_some()) {
            self.active_tab = existing;
            self.retarget_same_buffer_view(cx);
            self.sync_toolbar_to_active_tab();
            cx.notify();
            return;
        }
        let connections = crate::connection::ConnectionStore::global()
            .list()
            .iter()
            .filter(|p| {
                matches!(
                    p.database_type,
                    DatabaseType::SqlServer | DatabaseType::AzureSqlDatabase
                )
            })
            .map(|p| p.name.clone())
            .collect();
        let view = cx.new(|cx| ReportServersView::new(connections, window, cx));
        cx.subscribe_in(&view, window, Self::handle_report_servers_event)
            .detach();
        let editor = cx.new(SqlEditor::new);
        let results = cx.new(ResultsView::new);
        self.tab_counter += 1;
        let mut tab = QueryTab::new(
            format!("tab-{}", self.tab_counter),
            crate::localization::text("report_servers.tab_title"),
            editor,
            results,
        );
        tab.auto_named = false;
        tab.report_servers = Some(view);
        self.tabs.push(tab);
        self.active_tab = self.tabs.len() - 1;
        self.retarget_same_buffer_view(cx);
        self.sync_toolbar_to_active_tab();
        cx.notify();
    }

    fn handle_report_servers_event(
        &mut self,
        view: &Entity<ReportServersView>,
        event: &ReportServersEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ReportServersEvent::OpenSql(sql) => {
                self.new_tab(cx, Some(sql.clone()));
                cx.notify();
            }
            ReportServersEvent::ReadUsage {
                connection,
                queries,
                ticket,
            } => {
                let profile = crate::connection::ConnectionStore::global()
                    .list()
                    .iter()
                    .find(|p| p.name == *connection)
                    .cloned();
                let (view, ticket) = (view.clone(), *ticket);
                let Some(profile) = profile else {
                    let problem = crate::localization::format(
                        "report_servers.usage.connection_gone",
                        &[("name", connection.as_str())],
                    );
                    view.update(cx, |view, cx| view.usage_read(ticket, Err(problem), cx));
                    return;
                };
                let services = self.services_for_profile(&profile);
                let queries = queries.clone();
                let work = async move {
                    let mut sets = Vec::with_capacity(queries.len());
                    for sql in &queries {
                        let outcome = crate::tool_dialog::execute_collect_with_cap(
                            &services, &profile, sql, ROW_CAP,
                        )
                        .await;
                        sets.push(text_rows(outcome)?);
                    }
                    <[TextRows; 2]>::try_from(sets).map_err(|_| String::new())
                };
                crate::tool_dialog::run_async_service(cx, work, move |_: &mut Self, answer, cx| {
                    view.update(cx, |view, cx| view.usage_read(ticket, answer, cx));
                });
            }
        }
    }

    /// Explorer "Find Reports That Use This": asks the database what depends
    /// on the object, then opens the search on it.
    pub(super) fn find_reports_using(
        &mut self,
        context: &ExplorerActionContext,
        cx: &mut Context<Self>,
    ) {
        let Some(name) = context.name.clone() else {
            return;
        };
        let object = ObjectName {
            name,
            schema: context.schema.clone(),
            database: context.database.clone(),
        };
        let profile = self.resolve_explorer_target(
            context.server_id.as_ref(),
            context.database.as_deref(),
            cx,
        );
        let Some(window) = cx.active_window() else {
            return;
        };
        let target = profile.map(|profile| (self.services_for_profile(&profile), profile));
        let sql = dependents_query(&object);
        // Engine work needs the runtime's larger stacks.
        let task = crate::run_on_tokio(async move {
            match target {
                Some((services, profile)) => {
                    let outcome = crate::tool_dialog::execute_collect_with_cap(
                        &services, &profile, &sql, ROW_CAP,
                    )
                    .await;
                    text_rows(outcome).map(Some)
                }
                None => Ok(None),
            }
        });
        cx.spawn(async move |this, cx| {
            let answer = task.await;
            window
                .update(cx, |_, window, cx| {
                    this.update(cx, |this, cx| {
                        // Without it the search still finds direct uses, and
                        // says that the rest is not known.
                        let lookup = answer.and_then(|rows| {
                            rows.map(|rows| Lookup::from_rows(&rows, &object))
                                .transpose()
                                .map_err(|e| crate::localization::message(e.text().message()))
                        });
                        let lookup = lookup.unwrap_or_else(|problem| {
                            this.set_status(
                                StatusLevel::Warning,
                                crate::localization::format(
                                    "report_servers.impact.dependents_unread",
                                    &[("detail", problem.as_str())],
                                ),
                            );
                            None
                        });
                        this.open_report_servers_tab(window, cx);
                        if let Some(view) = this
                            .tabs
                            .get(this.active_tab)
                            .and_then(|tab| tab.report_servers.clone())
                        {
                            view.update(cx, |view, cx| {
                                view.ask_about(object, lookup, window, cx);
                            });
                        }
                    })
                    .ok();
                })
                .ok();
        })
        .detach();
    }
}
