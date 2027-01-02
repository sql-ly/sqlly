//! The form that makes or changes a key.

use chrono::{DateTime, Utc};
use gpui::prelude::*;
use gpui::{App, Context, Div, Entity, Window, px};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{Input, InputState};
use sqlly_services::agent_hub::key::{parse_columns, parse_names, show_columns};
use sqlly_services::agent_hub::{AgentKey, AgentScope, ColumnRule, tools};
use sqlly_services::mcp::policy::ConnectionScope;

use super::{HubView, column, dim, heading, panel, row};
use crate::localization::{format as message, text};
use crate::theme::Theme;

const DEFAULT_DAYS: &str = "90";

pub(super) struct Form {
    /// The key being changed; `None` for a new one.
    pub key: Option<AgentKey>,
    pub name: Entity<InputState>,
    days: Entity<InputState>,
    databases: Entity<InputState>,
    tables: Entity<InputState>,
    deny_tables: Entity<InputState>,
    only_columns: Entity<InputState>,
    hidden_columns: Entity<InputState>,
    trusted_views: Entity<InputState>,
    max_rows: Entity<InputState>,
    queries: Entity<InputState>,
    changes: Entity<InputState>,
    rows_per_day: Entity<InputState>,
    connections: ConnectionScope,
    tools: Vec<String>,
    propose_changes: bool,
    mask_personal_data: bool,
    saved_resources: bool,
}

impl Form {
    pub fn new(key: Option<AgentKey>, window: &mut Window, cx: &mut Context<HubView>) -> Self {
        let scope = key.as_ref().map(|k| k.scope.clone()).unwrap_or_default();
        let mut input =
            |value: String| cx.new(|cx| InputState::new(window, cx).default_value(value));
        Self {
            name: input(key.as_ref().map(|k| k.name.clone()).unwrap_or_default()),
            days: input(if key.is_some() {
                String::new()
            } else {
                DEFAULT_DAYS.into()
            }),
            databases: input(scope.databases.join(", ")),
            tables: input(scope.tables.allow.join(", ")),
            deny_tables: input(scope.tables.deny.join(", ")),
            only_columns: input(show_columns(&scope.columns, |rule| &rule.allow)),
            hidden_columns: input(show_columns(&scope.columns, |rule| &rule.deny)),
            trusted_views: input(scope.trusted_views.join(", ")),
            max_rows: input(scope.max_rows.to_string()),
            queries: input(scope.queries_per_minute.to_string()),
            changes: input(scope.changes_per_minute.to_string()),
            rows_per_day: input(
                scope
                    .rows_per_day
                    .map(|rows| rows.to_string())
                    .unwrap_or_default(),
            ),
            connections: scope.connections,
            tools: if scope.tools.is_empty() {
                tools::standard()
            } else {
                scope.tools
            },
            propose_changes: scope.propose_changes,
            mask_personal_data: scope.mask_personal_data,
            saved_resources: scope.saved_resources,
            key,
        }
    }

    pub fn scope(&self, cx: &App) -> Result<AgentScope, String> {
        let names = |input: &Entity<InputState>| parse_names(&input.read(cx).value());
        let mut columns = Vec::new();
        for (table, allow) in parse_columns(&self.only_columns.read(cx).value())? {
            columns.push(ColumnRule {
                table,
                allow,
                deny: Vec::new(),
            });
        }
        for (table, deny) in parse_columns(&self.hidden_columns.read(cx).value())? {
            columns.push(ColumnRule {
                table,
                allow: Vec::new(),
                deny,
            });
        }
        if self.tools.is_empty() {
            return Err(text("workbench.agent_hub.no_tools"));
        }
        let standard = tools::standard();
        let is_standard = self.tools.len() == standard.len()
            && standard.iter().all(|tool| self.tools.contains(tool));
        let mut scope = AgentScope {
            connections: self.connections.clone(),
            databases: names(&self.databases),
            columns,
            trusted_views: names(&self.trusted_views),
            tools: if is_standard {
                Vec::new()
            } else {
                self.tools.clone()
            },
            propose_changes: self.propose_changes,
            mask_personal_data: self.mask_personal_data,
            saved_resources: self.saved_resources,
            max_rows: number(&self.max_rows, "workbench.agent_hub.max_rows", cx)?,
            queries_per_minute: number(&self.queries, "workbench.agent_hub.queries_minute", cx)?,
            changes_per_minute: number(&self.changes, "workbench.agent_hub.changes_minute", cx)?,
            ..AgentScope::default()
        };
        scope.tables.allow = names(&self.tables);
        scope.tables.deny = names(&self.deny_tables);
        if !self.rows_per_day.read(cx).value().trim().is_empty() {
            let rows: u64 = number(&self.rows_per_day, "workbench.agent_hub.rows_day", cx)?;
            scope.rows_per_day = (rows > 0).then_some(rows);
        }
        match scope.problem() {
            Some(problem) => Err(problem),
            None => Ok(scope),
        }
    }

    pub fn ends(&self, now: DateTime<Utc>, cx: &App) -> Result<Option<DateTime<Utc>>, String> {
        if self.days.read(cx).value().trim().is_empty()
            && let Some(key) = &self.key
        {
            return Ok(key.expires_at);
        }
        let days: u16 = number(&self.days, "workbench.agent_hub.days", cx)?;
        Ok((days > 0).then(|| now + chrono::Duration::days(i64::from(days))))
    }
}

fn number<T: std::str::FromStr>(
    input: &Entity<InputState>,
    label: &str,
    cx: &App,
) -> Result<T, String> {
    input
        .read(cx)
        .value()
        .trim()
        .parse()
        .map_err(|_| message("workbench.agent_hub.bad_number", &[("field", text(label))]))
}

impl HubView {
    pub(super) fn form_section(&self, form: &Form, cx: &mut Context<Self>) -> Div {
        let field = |label: String, input: &Entity<InputState>| {
            column()
                .min_w(px(Theme::scaled(220.0)))
                .flex_1()
                .child(dim(label))
                .child(Input::new(input).small())
        };
        let labelled = |key: &str, input| field(text(key), input);
        let all = form.connections == ConnectionScope::All;
        let connections = self.ctx.connections();
        let mut picks = column().child(
            Checkbox::new("agent-hub-all-connections")
                .checked(all)
                .label(text("workbench.agent_hub.all_connections"))
                .tab_stop(true)
                .on_click(cx.listener(|this, on: &bool, _, cx| {
                    if let Some(form) = &mut this.form {
                        form.connections = if *on {
                            ConnectionScope::All
                        } else {
                            ConnectionScope::Allow(Vec::new())
                        };
                    }
                    cx.notify();
                })),
        );
        if connections.is_empty() {
            picks = picks.child(dim(text("workbench.agent_hub.no_connections")));
        }
        for (index, profile) in connections.iter().enumerate() {
            let id = profile.id.0;
            let on = match &form.connections {
                ConnectionScope::All => true,
                ConnectionScope::Allow(ids) => ids.contains(&id),
            };
            picks = picks.child(
                Checkbox::new(("agent-hub-connection", index))
                    .checked(on)
                    .disabled(all)
                    .label(profile.name.clone())
                    .tab_stop(true)
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        if let Some(Form {
                            connections: ConnectionScope::Allow(ids),
                            ..
                        }) = &mut this.form
                        {
                            ids.retain(|known| *known != id);
                            if *on {
                                ids.push(id);
                            }
                        }
                        cx.notify();
                    })),
            );
        }
        let mut groups = row();
        for (index, group) in tools::GROUPS.iter().enumerate() {
            let on = group
                .tools
                .iter()
                .all(|tool| form.tools.iter().any(|named| named == tool));
            groups = groups.child(
                Checkbox::new(("agent-hub-tools", index))
                    .checked(on)
                    .label(group_name(group.id))
                    .tab_stop(true)
                    .on_click(cx.listener(move |this, on: &bool, _, cx| {
                        if let Some(form) = &mut this.form {
                            let names = tools::GROUPS[index].tools;
                            form.tools.retain(|tool| !names.contains(&tool.as_str()));
                            if *on {
                                form.tools.extend(names.iter().map(|n| (*n).to_string()));
                            }
                        }
                        cx.notify();
                    })),
            );
        }
        let switch = |id: &'static str, key: &str, on: bool, set: fn(&mut Form, bool)| {
            Checkbox::new(id)
                .checked(on)
                .label(text(key))
                .tab_stop(true)
                .on_click(cx.listener(move |this, on: &bool, _, cx| {
                    if let Some(form) = &mut this.form {
                        set(form, *on);
                    }
                    cx.notify();
                }))
        };
        let (title, days) = match &form.key {
            Some(key) => (
                message("workbench.agent_hub.form_edit", &[("name", &key.name)]),
                text("workbench.agent_hub.days_keep"),
            ),
            None => (
                text("workbench.agent_hub.new_key"),
                text("workbench.agent_hub.days"),
            ),
        };
        panel()
            .child(heading(title))
            .child(
                row()
                    .child(labelled("workbench.agent_hub.name", &form.name))
                    .child(field(days, &form.days)),
            )
            .child(dim(text("workbench.agent_hub.connections")))
            .child(picks)
            .child(
                row()
                    .child(labelled("workbench.agent_hub.databases", &form.databases))
                    .child(labelled("workbench.agent_hub.tables", &form.tables))
                    .child(labelled(
                        "workbench.agent_hub.deny_tables",
                        &form.deny_tables,
                    )),
            )
            .child(dim(text("workbench.agent_hub.lists_note")))
            .child(
                row()
                    .child(labelled(
                        "workbench.agent_hub.only_columns",
                        &form.only_columns,
                    ))
                    .child(labelled(
                        "workbench.agent_hub.hidden_columns",
                        &form.hidden_columns,
                    ))
                    .child(labelled(
                        "workbench.agent_hub.trusted_views",
                        &form.trusted_views,
                    )),
            )
            .child(dim(text("workbench.agent_hub.columns_note")))
            .child(dim(text("workbench.agent_hub.tools")))
            .child(groups)
            .child(
                column()
                    .child(switch(
                        "agent-hub-propose",
                        "workbench.agent_hub.propose",
                        form.propose_changes,
                        |form, on| form.propose_changes = on,
                    ))
                    .child(switch(
                        "agent-hub-mask",
                        "workbench.agent_hub.mask",
                        form.mask_personal_data,
                        |form, on| form.mask_personal_data = on,
                    ))
                    .child(switch(
                        "agent-hub-saved",
                        "workbench.agent_hub.saved",
                        form.saved_resources,
                        |form, on| form.saved_resources = on,
                    )),
            )
            .child(
                row()
                    .child(labelled("workbench.agent_hub.max_rows", &form.max_rows))
                    .child(labelled(
                        "workbench.agent_hub.queries_minute",
                        &form.queries,
                    ))
                    .child(labelled(
                        "workbench.agent_hub.changes_minute",
                        &form.changes,
                    ))
                    .child(labelled("workbench.agent_hub.rows_day", &form.rows_per_day)),
            )
            .child(
                row()
                    .child(
                        Button::new("agent-hub-save")
                            .small()
                            .primary()
                            .label(text("workbench.agent_hub.save"))
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    )
                    .child(
                        Button::new("agent-hub-cancel")
                            .small()
                            .label(text("workbench.agent_hub.cancel"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.form = None;
                                this.notice = None;
                                cx.notify();
                            })),
                    ),
            )
    }
}

fn group_name(id: &str) -> String {
    text(match id {
        "explore" => "workbench.agent_hub.group_explore",
        "data" => "workbench.agent_hub.group_data",
        "analyze" => "workbench.agent_hub.group_analyze",
        "change" => "workbench.agent_hub.group_change",
        "app" => "workbench.agent_hub.group_app",
        "memory" => "workbench.agent_hub.group_memory",
        "commands" => "workbench.agent_hub.group_commands",
        "lance" => return "LanceDB".into(),
        "kusto" => return "Kusto".into(),
        _ => return "Microsoft Fabric".into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_tool_group_has_a_name_of_its_own() {
        let mut names: Vec<String> = tools::GROUPS.iter().map(|g| group_name(g.id)).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), tools::GROUPS.len());
    }
}
