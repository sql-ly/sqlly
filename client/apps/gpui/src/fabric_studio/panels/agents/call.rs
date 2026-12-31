//! Reviewing and approving a tool call. Nothing is sent to a server's tool
//! from anywhere else in the app.

use sqlly_fabric::agents::approval::{Access, ApprovedCall, CallAnswer, SqlEffect};
use sqlly_fabric::agents::data_agents::question_call;
use sqlly_fabric::agents::mcp_wire::{ArgumentProblem, parse_arguments};
use sqlly_intel::query::safety::classify_select_only_for;

use super::super::super::endpoint::EndpointAction;
#[cfg(not(target_arch = "wasm32"))]
use super::super::super::{live::Progress, transport::LiveSession};
#[cfg(not(target_arch = "wasm32"))]
use super::views::call_failure_text;
use super::*;

impl FabricStudioView {
    /// Prepares the question for the chosen agent. Its tool list is read
    /// first, without the question, because the tool's name is not fixed.
    pub(super) fn review_question(&mut self, cx: &mut Context<Self>) {
        let agents = &mut self.panels.agents;
        agents.problem = None;
        let Some(server) = agents.server_at(agents.agent.as_ref()) else {
            return;
        };
        let question = area_text(&agents.question, cx).trim().to_string();
        if question.is_empty() {
            agents.problem = Some(t("fabric_studio.agents.question_empty"));
            cx.notify();
            return;
        }
        if self.state.is_sample() {
            let list = sample::tools(server.kind);
            self.plan_question(server, &question, Ok(list), cx);
            return;
        }
        agents_running(self, &server);
        let url = server.url.clone();
        self.fetch_tools(
            url,
            move |this, _, result, cx| {
                this.panels.agents.running = None;
                this.plan_question(server, &question, result, cx);
            },
            cx,
        );
        cx.notify();
    }

    fn plan_question(
        &mut self,
        server: McpServer,
        question: &str,
        tools: Result<ToolList, CallFailure>,
        cx: &mut Context<Self>,
    ) {
        match tools {
            Ok(list) => match question_call(&list.tools, question) {
                Some((tool, arguments)) => {
                    let access = self.panels.agents.read_only.access(&server, &tool);
                    self.show_plan(CallPlan::new(server, tool, arguments, access));
                }
                None => {
                    self.panels.agents.problem = Some(t("fabric_studio.agents.agent_tool_unclear"));
                }
            },
            Err(failure) => {
                self.panels.agents.answer = Some(Answer {
                    server: server_title(&server),
                    tool: t("fabric_studio.agents.tool_list_name"),
                    result: Err(failure),
                });
            }
        }
        cx.notify();
    }

    pub(super) fn review_tool_call(&mut self, cx: &mut Context<Self>) {
        let agents = &mut self.panels.agents;
        agents.problem = None;
        let Some(server) = agents.server_at(agents.server.as_ref()) else {
            return;
        };
        let tool = agents
            .tools
            .get(&server.url)
            .and_then(Load::ready)
            .and_then(|list| {
                let name = agents.tool.as_ref()?;
                list.tools.iter().find(|t| &t.name == name).cloned()
            });
        let Some(tool) = tool else {
            return;
        };
        let access = agents.read_only.access(&server, &tool);
        let plan = parse_arguments(&area_text(&agents.arguments, cx))
            .and_then(|arguments| CallPlan::new(server, tool, arguments, access))
            .map(with_safety_check);
        self.show_plan(plan);
        cx.notify();
    }

    fn show_plan(&mut self, plan: Result<CallPlan, ArgumentProblem>) {
        let agents = &mut self.panels.agents;
        match plan {
            Ok(plan) => {
                agents.answer = None;
                agents.clear_typed = true;
                agents.plan = Some(plan);
            }
            Err(ArgumentProblem::NotAnObject) => {
                agents.problem = Some(t("fabric_studio.agents.arguments_not_object"));
            }
            Err(ArgumentProblem::Missing(name)) => {
                agents.problem = Some(tf(
                    "fabric_studio.agents.argument_missing",
                    &[("name", name.as_str())],
                ));
            }
            Err(ArgumentProblem::Unknown(name)) => {
                agents.problem = Some(tf(
                    "fabric_studio.agents.argument_unknown",
                    &[("name", name.as_str())],
                ));
            }
        }
    }

    pub(super) fn render_call_approval(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let agents = &self.panels.agents;
        let Some(plan) = &agents.plan else {
            return div().into_any_element();
        };
        let server = plan.server();
        let query_tab = plan.needs_query_tab();
        let typed_ok = !plan.needs_typed_name()
            || agents.typed_tool.read(cx).value().trim() == plan.tool().name;
        let mut facts = div().px(s(16.0)).flex().flex_col();
        for (label, value) in [
            (
                "fabric_studio.agents.approve_server",
                match server.kind {
                    ServerKind::Core => server_title(server),
                    kind => format!(
                        "{} · {} · {}",
                        server_title(server),
                        kind_label(kind),
                        server.workspace_name
                    ),
                },
            ),
            (
                "fabric_studio.agents.approve_tool",
                plan.tool().name.clone(),
            ),
        ] {
            facts = facts.child(self.fact_row(t(label), value, false, None, cx));
        }
        facts = facts.child(self.fact_row(
            t("fabric_studio.agents.approve_address"),
            server.url.clone(),
            true,
            None,
            cx,
        ));
        let effect = match (plan.sql_effect(), plan.access(), server.kind) {
            (Some(SqlEffect::Changes { reason }), ..) => tf(
                "fabric_studio.agents.effect_sql_changes",
                &[("reason", reason.as_str())],
            ),
            (_, _, ServerKind::DataAgent) if !plan.needs_typed_name() => {
                t("fabric_studio.agents.effect_question")
            }
            (Some(SqlEffect::SelectOnly), Access::Write, ServerKind::Warehouse) => {
                t("fabric_studio.agents.effect_sql_select")
            }
            (_, Access::Write, _) => t("fabric_studio.agents.effect_may_change"),
            (_, Access::Read, _) => t("fabric_studio.agents.effect_reads"),
        };
        let mut col = div()
            .flex()
            .flex_col()
            .pb(s(16.0))
            .child(heading(t(if query_tab {
                "fabric_studio.agents.not_sent_title"
            } else {
                "fabric_studio.agents.approve_title"
            })))
            .child(facts)
            .child(dim_text(effect).text_color(Theme::text()))
            .child(heading(t(if query_tab {
                "fabric_studio.agents.arguments_label"
            } else {
                "fabric_studio.agents.approve_arguments"
            })))
            .child(padded(
                div()
                    .id("fabric-agents-plan-arguments")
                    .max_h(s(280.0))
                    .overflow_y_scroll()
                    .p(s(10.0))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(s(4.0))
                    .whitespace_normal()
                    .font_family(mono())
                    .text_color(Theme::text())
                    .child(plan.arguments_text()),
            ))
            .child(dim_text(t(if query_tab {
                "fabric_studio.agents.not_sent_why"
            } else if self.state.is_sample() {
                "fabric_studio.agents.approve_sample"
            } else if server.kind == ServerKind::DataAgent && !plan.needs_typed_name() {
                "fabric_studio.agents.ask_egress"
            } else {
                "fabric_studio.agents.approve_egress"
            })));
        if query_tab {
            // The sample has nothing to connect to.
            let can_open = !self.state.is_sample()
                && plan.server().item.is_some()
                && plan.query_text().is_some();
            return col
                .child(padded(
                    div()
                        .flex()
                        .flex_row()
                        .gap(s(8.0))
                        .when(can_open, |row| {
                            row.child(
                                Button::new("fabric-agents-query-tab")
                                    .small()
                                    .primary()
                                    .label(t("fabric_studio.schema.open_script"))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.open_call_in_query_tab(cx);
                                    })),
                            )
                        })
                        .child(self.render_reject_button(cx)),
                ))
                .into_any_element();
        }
        if plan.needs_typed_name() {
            col = col
                .child(dim_text(tf(
                    "fabric_studio.agents.type_tool_name",
                    &[("tool", plan.tool().name.as_str())],
                )))
                .child(padded(
                    div()
                        .w(s(320.0))
                        .child(Input::new(&agents.typed_tool).small()),
                ));
        }
        col.child(padded(
            div()
                .flex()
                .flex_row()
                .gap(s(8.0))
                .child(primary_button(
                    Button::new("fabric-agents-approve")
                        .small()
                        .label(t("fabric_studio.agents.approve"))
                        .on_click(cx.listener(|this, _, _, cx| this.approve_call(cx))),
                    !typed_ok,
                ))
                .child(self.render_reject_button(cx)),
        ))
        .into_any_element()
    }

    fn render_reject_button(&self, cx: &mut Context<Self>) -> Button {
        Button::new("fabric-agents-reject")
            .small()
            .outline()
            .label(t("fabric_studio.agents.reject"))
            .on_click(cx.listener(|this, _, _, cx| {
                this.panels.agents.plan = None;
                cx.notify();
            }))
    }

    /// Opens the statement of a call that is not sent in a query tab on the
    /// item's own connection. It does not run by itself there.
    fn open_call_in_query_tab(&mut self, cx: &mut Context<Self>) {
        let Some(plan) = &self.panels.agents.plan else {
            return;
        };
        let (Some(item), Some(text)) = (plan.server().item.clone(), plan.query_text()) else {
            return;
        };
        let text = text.to_string();
        let action = match plan.server().kind {
            ServerKind::Warehouse => EndpointAction::OpenSql(text),
            ServerKind::Eventhouse => EndpointAction::OpenKql(text),
            ServerKind::Core | ServerKind::DataAgent => return,
        };
        self.panels.agents.plan = None;
        self.endpoint_action(item, action, cx);
        cx.notify();
    }

    fn approve_call(&mut self, cx: &mut Context<Self>) {
        let agents = &mut self.panels.agents;
        let Some(plan) = agents.plan.take() else {
            return;
        };
        let answer = if plan.needs_typed_name() {
            CallAnswer::TypedTool(agents.typed_tool.read(cx).value().to_string())
        } else {
            CallAnswer::Accepted
        };
        let server = plan.server().clone();
        let tool = plan.tool().name.clone();
        let again = plan.clone();
        let changes = plan.access() == Access::Write;
        let Ok(call) = plan.approve(&answer) else {
            // The name does not match, or it is not sent at all: the card stays.
            agents.plan = Some(again);
            cx.notify();
            return;
        };
        if self.state.is_sample() {
            self.panels.agents.answer = Some(Answer {
                server: server_title(&server),
                tool,
                result: Ok(sample::answer(server.kind)),
            });
        } else {
            agents_running(self, &server);
            self.send_call(call, &server, tool, changes, cx);
        }
        cx.notify();
    }

    /// `changes`: the tool is not marked as only reading, so its answer must
    /// reach the user even after a reload.
    #[cfg(not(target_arch = "wasm32"))]
    fn send_call(
        &mut self,
        call: ApprovedCall,
        server: &McpServer,
        tool: String,
        changes: bool,
        cx: &mut Context<Self>,
    ) {
        type Called = Result<Result<ToolAnswer, McpError>, Failure>;
        let title = server_title(server);
        let mut change = self.sent_change(None, format!("{title}: {tool}"));
        if !server.workspace_name.is_empty() {
            change.workspace = Some(server.workspace_name.clone());
        }
        let work = async move |live: LiveSession, _progress: Progress| live.mcp_call(call).await;
        let apply = move |this: &mut Self, result: Called, cx: &mut Context<Self>| {
            let result = match result {
                Ok(r) => r.map_err(CallFailure::Mcp),
                Err(f) => Err(CallFailure::Studio(f)),
            };
            this.panels.agents.running = None;
            this.panels.agents.answer = Some(Answer {
                server: title,
                tool,
                result,
            });
            cx.notify();
        };
        let op = Op::Panel(Section::Agents);
        if changes {
            let scope = sqlly_fabric::rest::FABRIC_SCOPE;
            self.send_change(scope, op, change, cx, work, late_answer, apply);
        } else {
            self.with_token(op, cx, work, apply);
        }
    }

    #[cfg(target_arch = "wasm32")]
    fn send_call(
        &mut self,
        _call: ApprovedCall,
        server: &McpServer,
        tool: String,
        _changes: bool,
        _cx: &mut Context<Self>,
    ) {
        self.panels.agents.running = None;
        self.panels.agents.answer = Some(Answer {
            server: server_title(server),
            tool,
            result: Err(CallFailure::Studio(Failure::NotAvailableLive)),
        });
    }
}

/// Longest part of a tool's answer shown in the line above the sections.
#[cfg(not(target_arch = "wasm32"))]
const LATE_ANSWER_CHARS: usize = 300;

/// The answer of a tool whose section shows other data by now.
#[cfg(not(target_arch = "wasm32"))]
fn late_answer(result: &Result<Result<ToolAnswer, McpError>, Failure>) -> (Severity, String) {
    match result {
        Ok(Ok(answer)) => {
            let mut text: String = answer.text.chars().take(LATE_ANSWER_CHARS).collect();
            if text.len() < answer.text.len() {
                text.push('…');
            }
            let (tone, key) = if answer.is_error {
                (Severity::Error, "fabric_studio.late_change.tool_error")
            } else {
                (Severity::Info, "fabric_studio.late_change.tool_answer")
            };
            (tone, tf(key, &[("answer", text.as_str())]))
        }
        Ok(Err(e)) => (
            if matches!(e, McpError::OutcomeUnknown(_)) {
                Severity::Warning
            } else {
                Severity::Error
            },
            call_failure_text(&CallFailure::Mcp(e.clone())),
        ),
        Err(f) => (
            Severity::Error,
            call_failure_text(&CallFailure::Studio(f.clone())),
        ),
    }
}

fn agents_running(view: &mut FabricStudioView, server: &McpServer) {
    view.panels.agents.answer = None;
    view.panels.agents.running = Some(server_title(server));
}

/// Adds the editor's own safety check of the SQL or KQL a call carries.
fn with_safety_check(plan: CallPlan) -> CallPlan {
    plan.checked(|kind, text| {
        let engine = match kind {
            ServerKind::Eventhouse => sqlly_core::DatabaseType::Kusto,
            _ => sqlly_core::DatabaseType::SqlServer,
        };
        let check = classify_select_only_for(engine, text);
        if check.select_only {
            SqlEffect::SelectOnly
        } else {
            SqlEffect::Changes {
                reason: check
                    .reason_message()
                    .map(|m| crate::localization::message(&m))
                    .unwrap_or_default(),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool has no connection whose rules could stop a change.
    #[gpui::test]
    fn a_statement_that_changes_data_is_not_sent(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            if cx.try_global::<gpui_component::Theme>().is_none() {
                gpui_component::init(cx);
            }
        });
        // The view is not drawn: only what it holds matters.
        let window = cx.add_window(|_, _| gpui::Empty);
        let view = window
            .update(cx, |_, window, cx| {
                cx.new(|cx| {
                    let mut view = FabricStudioView::new(None, window, cx);
                    view.load_sample(cx);
                    view
                })
            })
            .expect("window");
        cx.run_until_parked();
        let answered = |kind: ServerKind, text: &str, cx: &mut gpui::TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    view.update(cx, |view, cx| {
                        let inventory = view.state.inventory.ready().expect("the sample");
                        let all = sqlly_fabric::agents::servers::servers(inventory);
                        let server = all.into_iter().find(|s| s.kind == kind).expect("a server");
                        let tool = sample::tools(kind).tools.remove(0);
                        let name = tool.name.clone();
                        let argument = tool.sole_text_argument().expect("one text");
                        let arguments = [(argument, text.into())].into_iter().collect();
                        let plan = CallPlan::new(server, tool, arguments, Access::Write);
                        view.show_plan(plan.map(with_safety_check));
                        let agents = &mut view.panels.agents;
                        agents
                            .typed_tool
                            .update(cx, |input, cx| input.set_value(name, window, cx));
                        view.approve_call(cx);
                        let agents = &view.panels.agents;
                        assert_eq!(agents.plan.is_none(), agents.answer.is_some());
                        agents.answer.is_some()
                    })
                })
                .expect("window")
        };
        assert!(answered(ServerKind::Warehouse, "SELECT 1", cx));
        assert!(!answered(ServerKind::Warehouse, "UPDATE t SET a = 1", cx));
        assert!(!answered(
            ServerKind::Warehouse,
            "SELECT 1; DROP TABLE t",
            cx
        ));
        assert!(answered(ServerKind::Eventhouse, ".show tables", cx));
        assert!(answered(ServerKind::Eventhouse, "Orders | count", cx));
        // Written as a number: the browser fonts need a glyph for every symbol here.
        let separator = char::from_u32(0x2028).expect("a line separator");
        let after_separator = format!("print 1 // a{separator}.drop table t");
        for kql in [
            ".drop table t",
            "print 1 | evaluate sql_request('Server=s', 'UPDATE t SET a = 1')",
            "set request_external_table_disabled = false; T",
            "print 1 // a\r.drop table t",
            &after_separator,
        ] {
            assert!(!answered(ServerKind::Eventhouse, kql, cx), "{kql:?}");
        }
    }
}
