//! The data agents and MCP servers views.

use gpui_component::checkbox::Checkbox;
use gpui_component::input::Textarea;
use sqlly_core::{CellValue, ResultColumn};
use sqlly_fabric::agents::approval::Access;
use sqlly_fabric::agents::data_agents::AgentSource;

use super::*;

/// Most characters of an answer drawn; Copy still copies all of it.
const SHOWN_ANSWER_CHARS: usize = 20_000;
const GRID_MAX_ROWS: usize = 10;

impl FabricStudioView {
    pub(super) fn render_data_agents(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let agents = &self.panels.agents;
        let none = agents
            .directory
            .as_ref()
            .is_none_or(|(_, d)| d.agents.is_empty());
        if none {
            let partial = self
                .state
                .inventory
                .ready()
                .is_some_and(|inventory| !inventory.complete);
            return self.render_pane_empty(
                t("fabric_studio.agents.no_agents_title"),
                t(if partial {
                    "fabric_studio.agents.no_agents_partial_body"
                } else {
                    "fabric_studio.agents.no_agents_body"
                }),
            );
        }
        let mut col = div().flex().flex_col().pb(s(16.0)).child(padded(
            div().w(s(420.0)).child(
                Select::new(&agents.agent_picker)
                    .small()
                    .placeholder(t("fabric_studio.agents.pick_agent")),
            ),
        ));
        let Some(server) = agents.server_at(agents.agent.as_ref()) else {
            return col
                .child(dim_text(t("fabric_studio.agents.pick_agent_hint")))
                .into_any_element();
        };
        let Some(key) = server.item.clone() else {
            return col.into_any_element();
        };
        let summary = match agents.summaries.get(&key) {
            None | Some(Load::NotLoaded | Load::Loading) => {
                return col
                    .child(dim_text(t("fabric_studio.agents.loading_agent")))
                    .into_any_element();
            }
            Some(Load::Failed(f)) => {
                let f = f.clone();
                return col
                    .child(self.render_failure(&f, RetryTarget::Panel(Section::Agents), cx))
                    .into_any_element();
            }
            Some(Load::Ready(summary)) => summary.clone(),
        };
        let mut facts = div().px(s(16.0)).flex().flex_col();
        facts = facts.child(self.fact_row(
            t("fabric_studio.agents.state_label"),
            t(if summary.published {
                "fabric_studio.agents.state_published"
            } else {
                "fabric_studio.agents.state_draft"
            }),
            false,
            None,
            cx,
        ));
        for (label, text) in [
            (
                "fabric_studio.agents.description_label",
                &summary.description,
            ),
            (
                "fabric_studio.agents.instructions_label",
                &summary.instructions,
            ),
        ] {
            if !text.is_empty() {
                facts = facts.child(long_fact(t(label), text.clone()));
            }
        }
        col = col.child(facts);
        if summary.unreadable > 0 {
            col = col.child(dim_text(tf(
                "fabric_studio.agents.unreadable_parts",
                &[("count", summary.unreadable.to_string().as_str())],
            )));
        }
        col = col.child(heading(t("fabric_studio.agents.sources_title")));
        col = match self.sources_grid(&key, &summary.sources, cx) {
            Some(grid) => col.child(grid),
            None => col.child(dim_text(t("fabric_studio.agents.no_sources"))),
        };
        col = col
            .child(heading(t("fabric_studio.agents.ask_title")))
            .child(padded(
                div()
                    .max_w(s(760.0))
                    .child(Textarea::new(&self.panels.agents.question)),
            ))
            .child(dim_text(t("fabric_studio.agents.ask_egress")));
        let busy = self.panels.agents.running.is_some();
        let mut actions = div()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .child(primary_button(
                Button::new("fabric-agents-review-question")
                    .small()
                    .label(t("fabric_studio.agents.review_call"))
                    .on_click(cx.listener(|this, _, _, cx| this.review_question(cx))),
                busy || !summary.published,
            ));
        if !summary.published {
            actions = actions.child(disabled_reason(t("fabric_studio.agents.not_published")));
        }
        col.child(padded(actions))
            .children(self.render_outcome(cx))
            .into_any_element()
    }

    pub(super) fn render_mcp_servers(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let agents = &self.panels.agents;
        let server = agents.server_at(agents.server.as_ref());
        let loading = server
            .as_ref()
            .and_then(|s| agents.tools.get(&s.url))
            .is_some_and(Load::is_loading);
        let mut col = div()
            .flex()
            .flex_col()
            .pb(s(16.0))
            .child(dim_text(t("fabric_studio.agents.servers_intro")))
            .child(padded(
                div()
                    .flex()
                    .flex_row()
                    .flex_wrap()
                    .items_center()
                    .gap(s(8.0))
                    .child(
                        div().w(s(420.0)).child(
                            Select::new(&agents.server_picker)
                                .small()
                                .placeholder(t("fabric_studio.agents.pick_server")),
                        ),
                    )
                    .child(primary_button(
                        Button::new("fabric-agents-load-tools")
                            .small()
                            .label(t("fabric_studio.agents.load_tools"))
                            .on_click(cx.listener(|this, _, _, cx| this.load_server_tools(cx))),
                        server.is_none() || loading,
                    )),
            ));
        let Some(server) = server else {
            return col.into_any_element();
        };
        if server.kind.is_preview() {
            col = col.child(dim_text(t("fabric_studio.agents.preview_note")));
        }
        let list = match agents.tools.get(&server.url) {
            None | Some(Load::NotLoaded) => return col.into_any_element(),
            Some(Load::Loading) => {
                return col
                    .child(dim_text(t("fabric_studio.agents.loading_tools")))
                    .into_any_element();
            }
            Some(Load::Failed(f)) => {
                let f = f.clone();
                return col
                    .child(self.render_failure(&f, RetryTarget::Panel(Section::Agents), cx))
                    .into_any_element();
            }
            Some(Load::Ready(list)) => list,
        };
        col = col
            .child(heading(tf(
                "fabric_studio.agents.tools_title",
                &[("count", list.tools.len().to_string().as_str())],
            )))
            .child(padded(
                div().w(s(420.0)).child(
                    Select::new(&agents.tool_picker)
                        .small()
                        .placeholder(t("fabric_studio.agents.pick_tool")),
                ),
            ));
        if list.dropped > 0 {
            col = col.child(dim_text(tf(
                "fabric_studio.agents.tools_dropped",
                &[("count", list.dropped.to_string().as_str())],
            )));
        }
        if list.cut {
            col = col.child(dim_text(t("fabric_studio.agents.tools_cut")));
        }
        let tool = agents
            .tool
            .as_ref()
            .and_then(|name| list.tools.iter().find(|t| &t.name == name))
            .cloned();
        if let Some(tool) = tool {
            let reads_only = agents.read_only.access(&server, &tool) == Access::Read;
            let names = tool.argument_names().join(", ");
            let required = tool.required().join(", ");
            let this = cx.entity();
            let mut facts = div().px(s(16.0)).flex().flex_col();
            if !tool.description.is_empty() {
                facts = facts.child(long_fact(
                    t("fabric_studio.agents.server_says"),
                    tool.description.clone(),
                ));
            }
            for (label, value) in [
                ("fabric_studio.agents.arguments_label", names),
                ("fabric_studio.agents.required_label", required),
            ] {
                if !value.is_empty() {
                    facts = facts.child(long_fact(t(label), value));
                }
            }
            col = col
                .child(facts)
                .child(padded(
                    Checkbox::new("fabric-agents-reads-only")
                        .checked(reads_only)
                        .label(t("fabric_studio.agents.reads_only"))
                        .tab_stop(true)
                        .on_click(move |checked: &bool, _, app| {
                            let (server, tool, checked) = (server.clone(), tool.clone(), *checked);
                            this.update(app, |this, cx| {
                                this.panels.agents.read_only.set(&server, &tool, checked);
                                cx.notify();
                            });
                        }),
                ))
                .child(dim_text(t("fabric_studio.agents.reads_only_hint")))
                .child(padded(
                    div()
                        .max_w(s(760.0))
                        .child(Textarea::new(&self.panels.agents.arguments)),
                ))
                .child(padded(
                    div().flex().flex_row().child(primary_button(
                        Button::new("fabric-agents-review-tool")
                            .small()
                            .label(t("fabric_studio.agents.review_call"))
                            .on_click(cx.listener(|this, _, _, cx| this.review_tool_call(cx))),
                        self.panels.agents.running.is_some(),
                    )),
                ));
        }
        col.children(self.render_outcome(cx)).into_any_element()
    }

    fn sources_grid(
        &self,
        key: &ResourceKey,
        sources: &[AgentSource],
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        if sources.is_empty() {
            return None;
        }
        let signature = (
            key.clone(),
            self.generation,
            crate::localization::chrome_revision(),
        );
        let grid = self
            .panels
            .agents
            .sources_grid
            .get_or_build(signature, || {
                let set = crate::tool_dialog::ToolQuerySet {
                    columns: [
                        "fabric_studio.agents.source_column",
                        "fabric_studio.agents.source_type_column",
                        "fabric_studio.agents.source_objects_column",
                        "fabric_studio.agents.source_examples_column",
                        "fabric_studio.agents.source_instructions_column",
                    ]
                    .into_iter()
                    .map(|key| ResultColumn {
                        name: t(key),
                        data_type: "nvarchar".to_string(),
                        nullable: false,
                    })
                    .collect(),
                    rows: sources
                        .iter()
                        .map(|source| {
                            [
                                source.name.clone(),
                                source.source_type.clone(),
                                source.selected.join(", "),
                                source.example_queries.to_string(),
                                source.instructions.clone(),
                            ]
                            .into_iter()
                            .map(CellValue::String)
                            .collect()
                        })
                        .collect(),
                };
                crate::tool_dialog::build_result_grid(&set, cx)
            })?;
        let rows = sources.len().min(GRID_MAX_ROWS) + 1;
        Some(
            div()
                .mx(s(16.0))
                .h(px(
                    rows as f32 * Theme::row_height() * 1.35 + Theme::scaled(12.0)
                ))
                .border_1()
                .border_color(Theme::border())
                .rounded(s(4.0))
                .overflow_hidden()
                .child(grid),
        )
    }

    /// What the last review or call came to: a problem, a wait or an answer.
    fn render_outcome(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let agents = &self.panels.agents;
        if let Some(problem) = &agents.problem {
            return Some(
                dim_text(problem.clone())
                    .text_color(Theme::error())
                    .into_any_element(),
            );
        }
        if let Some(server) = &agents.running {
            return Some(
                dim_text(tf(
                    "fabric_studio.agents.waiting",
                    &[("server", server.as_str())],
                ))
                .into_any_element(),
            );
        }
        let answer = agents.answer.as_ref()?;
        let title = heading(tf(
            "fabric_studio.agents.answer_title",
            &[
                ("server", answer.server.as_str()),
                ("tool", answer.tool.as_str()),
            ],
        ));
        let mut col = div().flex().flex_col().child(title);
        let reply = match &answer.result {
            Ok(reply) => reply,
            Err(failure) => {
                return Some(
                    col.child(dim_text(call_failure_text(failure)).text_color(Theme::error()))
                        .into_any_element(),
                );
            }
        };
        col = col.child(dim_text(t(if reply.is_error {
            "fabric_studio.agents.answer_is_error"
        } else {
            "fabric_studio.agents.answer_untrusted"
        })));
        let shown: String = reply.text.chars().take(SHOWN_ANSWER_CHARS).collect();
        let shortened = shown.len() < reply.text.len() || reply.cut;
        col = col.child(padded(
            div()
                .id("fabric-agents-answer")
                .max_h(s(360.0))
                .overflow_y_scroll()
                .p(s(10.0))
                .border_1()
                .border_color(Theme::border())
                .rounded(s(4.0))
                .whitespace_normal()
                .font_family(mono())
                .text_color(Theme::text())
                .child(shown),
        ));
        if shortened {
            col = col.child(dim_text(t("fabric_studio.agents.answer_shortened")));
        }
        if reply.omitted > 0 {
            col = col.child(dim_text(tf(
                "fabric_studio.agents.answer_omitted",
                &[("count", reply.omitted.to_string().as_str())],
            )));
        }
        let text = reply.text.clone();
        let mut buttons = div().flex().flex_row().gap(s(8.0)).child(
            Button::new("fabric-agents-copy-answer")
                .small()
                .outline()
                .label(t("fabric_studio.agents.copy_answer"))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.copy(text.clone(), "fabric_studio.notices.copied", cx)
                })),
        );
        if let Some(sql) = fenced_sql(&reply.text) {
            buttons = buttons.child(
                Button::new("fabric-agents-open-sql")
                    .small()
                    .outline()
                    .label(t("fabric_studio.agents.open_sql"))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.emit(FabricStudioEvent::OpenSqlInNewTab(sql.clone()))
                    })),
            );
        }
        Some(col.child(padded(buttons)).into_any_element())
    }
}

/// A label with text that may wrap over several lines.
fn long_fact(label: String, value: String) -> Div {
    div()
        .flex()
        .flex_row()
        .items_start()
        .gap(s(12.0))
        .py(s(4.0))
        .child(
            div()
                .w(s(132.0))
                .flex_none()
                .text_color(Theme::text_dim())
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .max_w(s(760.0))
                .whitespace_normal()
                .text_color(Theme::text())
                .child(value),
        )
}

pub(super) fn call_failure_text(failure: &CallFailure) -> String {
    match failure {
        CallFailure::Studio(f) => failure_line(f),
        CallFailure::Mcp(McpError::Api(e)) => api_error_line(e),
        CallFailure::Mcp(McpError::NeedsInput) => t("fabric_studio.agents.needs_input"),
        CallFailure::Mcp(McpError::OutcomeUnknown(detail)) => tf(
            "fabric_studio.agents.outcome_unknown",
            &[("detail", detail.as_str())],
        ),
        CallFailure::Mcp(McpError::Rpc { code, message }) => tf(
            "fabric_studio.agents.server_refused",
            &[
                ("code", code.to_string().as_str()),
                ("message", message.as_str()),
            ],
        ),
        CallFailure::Mcp(McpError::Protocol(version)) => tf(
            "fabric_studio.agents.unknown_protocol",
            &[("version", version.as_str())],
        ),
    }
}

/// The first ```` ```sql ```` block of an answer.
fn fenced_sql(text: &str) -> Option<String> {
    let start = text.to_ascii_lowercase().find("```sql")? + "```sql".len();
    let rest = text.get(start..)?;
    let sql = rest[..rest.find("```")?].trim();
    (!sql.is_empty()).then(|| sql.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_closed_sql_block_can_be_opened() {
        assert_eq!(
            fenced_sql("Answer: 4\n```SQL\nSELECT 1\n```\nmore").as_deref(),
            Some("SELECT 1")
        );
        assert_eq!(fenced_sql("```sql\nSELECT 1"), None);
        assert_eq!(fenced_sql("DROP TABLE t"), None);
    }
}
