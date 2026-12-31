//! Agents section: data agents, Fabric MCP servers and what Fabric's AI
//! features cost.
//!
//! What a server or agent answers is drawn as plain text. No answer starts a
//! request: every call goes through the approval card in [`call`].

mod call;
mod cost;
mod views;

use std::collections::HashMap;

use gpui_component::input::TextareaState;
use sqlly_fabric::agents::approval::{CallPlan, ReadOnlyTools};
use sqlly_fabric::agents::data_agents::{AgentSummary, data_agents, summarize};
use sqlly_fabric::agents::mcp::{McpError, ToolAnswer, ToolList};
use sqlly_fabric::agents::sample;
use sqlly_fabric::agents::servers::{McpServer, ServerKind, servers};
use sqlly_fabric::definition::decode_definition;

use super::super::*;
use super::PanelQueryResult;

pub(super) const ICON: AppIcon = AppIcon::AiAssistant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum View {
    DataAgents,
    Servers,
    Cost,
}

/// One entry of a picker in this section.
#[derive(Clone)]
struct Choice {
    value: String,
    title: SharedString,
    detail: SharedString,
}

impl SelectItem for Choice {
    type Value = String;

    fn title(&self) -> SharedString {
        self.title.clone()
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .flex()
            .flex_row()
            .gap(s(6.0))
            .min_w_0()
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(self.title.clone()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(self.detail.clone()),
            )
    }

    fn value(&self) -> &String {
        &self.value
    }

    fn matches(&self, query: &str) -> bool {
        let q = query.to_lowercase();
        self.title.to_lowercase().contains(&q) || self.detail.to_lowercase().contains(&q)
    }
}

type Picker = SelectState<SearchableVec<Choice>>;

/// Servers and data agents of the loaded tenant.
struct Directory {
    servers: Vec<McpServer>,
    /// Servers of data agents, in the agents' order.
    agents: Vec<McpServer>,
}

/// What a finished call shows.
struct Answer {
    server: String,
    tool: String,
    result: Result<ToolAnswer, CallFailure>,
}

enum CallFailure {
    Studio(Failure),
    Mcp(McpError),
}

pub(in crate::fabric_studio) struct PanelState {
    view: View,
    directory: Option<((u64, u64), Rc<Directory>)>,
    /// URL of the chosen data agent and of the chosen server.
    agent: Option<String>,
    server: Option<String>,
    tool: Option<String>,
    summaries: HashMap<ResourceKey, Load<AgentSummary>>,
    tools: HashMap<String, Load<ToolList>>,
    /// The tools the user said only read, until the next load or account.
    read_only: ReadOnlyTools,
    /// The call waiting for an answer.
    plan: Option<CallPlan>,
    /// Name of the server a request is running against.
    running: Option<String>,
    problem: Option<String>,
    answer: Option<Answer>,
    agent_picker: Entity<Picker>,
    server_picker: Entity<Picker>,
    tool_picker: Entity<Picker>,
    pickers_sig: Option<(u64, u64)>,
    tools_sig: Option<String>,
    question: Entity<TextareaState>,
    arguments: Entity<TextareaState>,
    typed_tool: Entity<InputState>,
    /// Text typed for another account or load is emptied on the next draw,
    /// which has the window that needs.
    clear_inputs: bool,
    clear_typed: bool,
    sources_grid:
        grid_cache::GridCache<(ResourceKey, u64, u64), Entity<sqlly_datatable::SqllyDataTable>>,
    cost: cost::CostState,
    _subscriptions: Vec<Subscription>,
}

impl PanelState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<FabricStudioView>) -> Self {
        let picker = |window: &mut Window, cx: &mut Context<FabricStudioView>| {
            cx.new(|cx| {
                SelectState::new(SearchableVec::new(Vec::<Choice>::new()), None, window, cx)
                    .searchable(true)
            })
        };
        let agent_picker = picker(window, cx);
        let server_picker = picker(window, cx);
        let tool_picker = picker(window, cx);
        let area = |key: &'static str, window: &mut Window, cx: &mut Context<FabricStudioView>| {
            cx.new(|cx| {
                TextareaState::new(window, cx)
                    .soft_wrap(true)
                    .auto_grow(3, 10)
                    .placeholder(crate::localization::input_placeholder(window, cx, key))
            })
        };
        let question = area("fabric_studio.agents.question_placeholder", window, cx);
        let arguments = area("fabric_studio.agents.arguments_placeholder", window, cx);
        let typed_tool = cx.new(|cx| InputState::new(window, cx));
        let subscriptions = vec![
            cx.subscribe_in(
                &agent_picker,
                window,
                |this, _, ev: &SelectEvent<SearchableVec<Choice>>, _, cx| {
                    if let SelectEvent::Confirm(Some(url)) = ev {
                        this.choose_agent(url.clone(), cx);
                    }
                },
            ),
            cx.subscribe_in(
                &server_picker,
                window,
                |this, _, ev: &SelectEvent<SearchableVec<Choice>>, _, cx| {
                    if let SelectEvent::Confirm(Some(url)) = ev {
                        let agents = &mut this.panels.agents;
                        agents.server = Some(url.clone());
                        agents.tool = None;
                        agents.problem = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(
                &tool_picker,
                window,
                |this, _, ev: &SelectEvent<SearchableVec<Choice>>, _, cx| {
                    if let SelectEvent::Confirm(Some(name)) = ev {
                        this.panels.agents.tool = Some(name.clone());
                        this.panels.agents.problem = None;
                        cx.notify();
                    }
                },
            ),
            cx.subscribe_in(&typed_tool, window, |_, _, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    cx.notify();
                }
            }),
        ];
        let cost = cost::CostState::new(window, cx);
        Self {
            view: View::DataAgents,
            directory: None,
            agent: None,
            server: None,
            tool: None,
            summaries: HashMap::new(),
            tools: HashMap::new(),
            read_only: ReadOnlyTools::default(),
            plan: None,
            running: None,
            problem: None,
            answer: None,
            agent_picker,
            server_picker,
            tool_picker,
            pickers_sig: None,
            tools_sig: None,
            question,
            arguments,
            typed_tool,
            clear_inputs: false,
            clear_typed: false,
            sources_grid: Default::default(),
            cost,
            _subscriptions: subscriptions,
        }
    }

    pub(super) fn reset(&mut self) {
        self.directory = None;
        self.agent = None;
        self.server = None;
        self.tool = None;
        self.summaries.clear();
        self.tools.clear();
        self.read_only = ReadOnlyTools::default();
        self.plan = None;
        self.running = None;
        self.problem = None;
        self.answer = None;
        self.pickers_sig = None;
        self.tools_sig = None;
        self.clear_inputs = true;
        self.clear_typed = true;
        self.sources_grid = Default::default();
    }

    fn server_at(&self, url: Option<&String>) -> Option<McpServer> {
        let (_, directory) = self.directory.as_ref()?;
        directory
            .servers
            .iter()
            .find(|s| Some(&s.url) == url)
            .cloned()
    }
}

impl FabricStudioView {
    pub(super) fn render_agents(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        self.sync_agents(window, cx);
        let view = self.panels.agents.view;
        let this = cx.entity();
        let header = self
            .section_header(Section::Agents, cx)
            .child(segmented_control(
                "fabric-agents-view",
                [
                    (View::DataAgents, t("fabric_studio.agents.view_data_agents")),
                    (View::Servers, t("fabric_studio.agents.view_servers")),
                    (View::Cost, t("fabric_studio.agents.view_cost")),
                ],
                view,
                move |view, _, app| {
                    this.update(app, |this, cx| {
                        this.panels.agents.view = view;
                        this.panels.agents.problem = None;
                        cx.notify();
                    });
                },
            ));
        let body = if view == View::Cost {
            // Rates and prices need no tenant.
            self.render_agents_cost(cx)
        } else if self.state.inventory.ready().is_none() {
            self.render_not_loaded(cx)
        } else if self.panels.agents.plan.is_some() {
            self.render_call_approval(cx)
        } else if view == View::DataAgents {
            self.render_data_agents(cx)
        } else {
            self.render_mcp_servers(cx)
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id("fabric-agents-body")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(body),
            )
            .into_any_element()
    }

    /// Reads the chosen agent or server again.
    pub(super) fn reload_agents(&mut self, cx: &mut Context<Self>) {
        match self.panels.agents.view {
            View::DataAgents => {
                if let Some(url) = self.panels.agents.agent.clone() {
                    if let Some(key) = self
                        .panels
                        .agents
                        .server_at(Some(&url))
                        .and_then(|s| s.item)
                    {
                        self.panels.agents.summaries.remove(&key);
                    }
                    self.choose_agent(url, cx);
                }
            }
            View::Servers => self.load_server_tools(cx),
            View::Cost => {}
        }
    }

    /// This section reads nothing over SQL.
    pub(super) fn apply_agents_query(
        &mut self,
        _request: u64,
        _result: PanelQueryResult,
        _cx: &mut Context<Self>,
    ) {
    }

    /// Brings the directory, pickers and inputs in step with the tenant.
    fn sync_agents(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.panels.agents.clear_inputs) {
            for area in [
                self.panels.agents.question.clone(),
                self.panels.agents.arguments.clone(),
            ] {
                area.update(cx, |state, cx| state.set_value("", window, cx));
            }
        }
        if std::mem::take(&mut self.panels.agents.clear_typed) {
            self.panels
                .agents
                .typed_tool
                .clone()
                .update(cx, |state, cx| state.set_value("", window, cx));
        }
        let sig = (self.generation, self.state.inv_rev);
        if self
            .panels
            .agents
            .directory
            .as_ref()
            .is_none_or(|(at, _)| *at != sig)
        {
            let directory = self.state.inventory.ready().map(|inventory| {
                let with_agents = self
                    .state
                    .is_sample()
                    .then(|| sample::with_agents(inventory));
                let inventory = with_agents.as_ref().unwrap_or(inventory);
                let servers = servers(inventory);
                let agents = data_agents(inventory)
                    .into_iter()
                    .filter_map(|a| {
                        servers
                            .iter()
                            .find(|s| s.item.as_ref() == Some(&a.key))
                            .cloned()
                    })
                    .collect();
                Rc::new(Directory { servers, agents })
            });
            self.panels.agents.directory = directory.map(|d| (sig, d));
        }
        let agents = &mut self.panels.agents;
        let Some((_, directory)) = agents.directory.clone() else {
            return;
        };
        if agents.pickers_sig != Some(sig) {
            agents.pickers_sig = Some(sig);
            let choices = |list: &[McpServer], with_kind: bool| {
                list.iter()
                    .map(|s| Choice {
                        value: s.url.clone(),
                        title: server_title(s).into(),
                        detail: if with_kind && s.kind != ServerKind::Core {
                            format!("{} · {}", kind_label(s.kind), s.workspace_name)
                        } else {
                            s.workspace_name.clone()
                        }
                        .into(),
                    })
                    .collect::<Vec<_>>()
            };
            for (picker, items, chosen) in [
                (
                    agents.agent_picker.clone(),
                    choices(&directory.agents, false),
                    agents.agent.clone(),
                ),
                (
                    agents.server_picker.clone(),
                    choices(&directory.servers, true),
                    agents.server.clone(),
                ),
            ] {
                picker.update(cx, |state, cx| {
                    state.set_items(SearchableVec::new(items), window, cx);
                    match &chosen {
                        Some(url) => state.set_selected_value(url, window, cx),
                        None => state.set_selected_index(None, window, cx),
                    }
                });
            }
        }
        // The tool picker belongs to one server's list.
        let agents = &mut self.panels.agents;
        let listed = agents
            .server
            .clone()
            .filter(|url| agents.tools.get(url).is_some_and(|l| l.ready().is_some()));
        if agents.tools_sig != listed {
            agents.tools_sig = listed.clone();
            let items: Vec<Choice> = listed
                .and_then(|url| agents.tools.get(&url)?.ready().map(|l| l.tools.clone()))
                .unwrap_or_default()
                .into_iter()
                .map(|tool| Choice {
                    value: tool.name.clone(),
                    title: tool.name.into(),
                    detail: SharedString::default(),
                })
                .collect();
            agents.tool_picker.clone().update(cx, |state, cx| {
                state.set_items(SearchableVec::new(items), window, cx);
                state.set_selected_index(None, window, cx);
            });
        }
    }

    fn choose_agent(&mut self, url: String, cx: &mut Context<Self>) {
        let agents = &mut self.panels.agents;
        agents.agent = Some(url.clone());
        agents.problem = None;
        let Some(key) = agents.server_at(Some(&url)).and_then(|s| s.item) else {
            return;
        };
        cx.notify();
        if agents
            .summaries
            .get(&key)
            .is_some_and(|l| l.is_loading() || l.ready().is_some())
        {
            return;
        }
        if self.state.is_sample() {
            let load = match sample::definition(&key) {
                Some(raw) => {
                    Load::Ready(summarize(&decode_definition(&raw, state::MAX_PART_BYTES)))
                }
                None => Load::Failed(Failure::NotSupported),
            };
            self.panels.agents.summaries.insert(key, load);
            return;
        }
        self.load_agent_summary(key, cx);
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn load_agent_summary(&mut self, key: ResourceKey, cx: &mut Context<Self>) {
        self.panels
            .agents
            .summaries
            .insert(key.clone(), Load::Loading);
        let wanted = key.clone();
        self.with_token(
            Op::Panel(Section::Agents),
            cx,
            async move |live, _progress| {
                let raw = live.client().get_definition(&wanted).await?;
                Ok::<_, ApiError>(summarize(&decode_definition(&raw, state::MAX_PART_BYTES)))
            },
            move |this, result, cx| {
                let load = match result {
                    Ok(Ok(summary)) => Load::Ready(summary),
                    Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                    Err(f) => Load::Failed(f),
                };
                this.panels.agents.summaries.insert(key, load);
                cx.notify();
            },
        );
    }

    #[cfg(target_arch = "wasm32")]
    fn load_agent_summary(&mut self, key: ResourceKey, _cx: &mut Context<Self>) {
        self.panels
            .agents
            .summaries
            .insert(key, Load::Failed(Failure::NotAvailableLive));
    }

    fn load_server_tools(&mut self, cx: &mut Context<Self>) {
        let agents = &mut self.panels.agents;
        let Some(server) = agents.server_at(agents.server.as_ref()) else {
            return;
        };
        agents.tool = None;
        agents.tools_sig = None;
        agents.problem = None;
        if self.state.is_sample() {
            let list = sample::tools(server.kind);
            self.panels
                .agents
                .tools
                .insert(server.url, Load::Ready(list));
        } else {
            self.panels
                .agents
                .tools
                .insert(server.url.clone(), Load::Loading);
            self.fetch_tools(
                server.url,
                |this, url, result, _| {
                    let load = match result {
                        Ok(list) => Load::Ready(list),
                        Err(CallFailure::Studio(f)) => Load::Failed(f),
                        Err(CallFailure::Mcp(McpError::Api(e))) => Load::Failed(Failure::Api(e)),
                        Err(CallFailure::Mcp(e)) => {
                            Load::Failed(Failure::Api(ApiError::InvalidResponse(e.to_string())))
                        }
                    };
                    this.panels.agents.tools.insert(url, load);
                },
                cx,
            );
        }
        cx.notify();
    }

    /// Lists a server's tools with the account's token, then runs `then`.
    fn fetch_tools(
        &mut self,
        url: String,
        then: impl FnOnce(&mut Self, String, Result<ToolList, CallFailure>, &mut Context<Self>)
        + 'static,
        cx: &mut Context<Self>,
    ) {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let wanted = url.clone();
            self.with_token(
                Op::Panel(Section::Agents),
                cx,
                async move |live, _progress| live.mcp_tools(&wanted).await,
                move |this, result, cx| {
                    let result = match result {
                        Ok(r) => r.map_err(CallFailure::Mcp),
                        Err(f) => Err(CallFailure::Studio(f)),
                    };
                    then(this, url, result, cx);
                    cx.notify();
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        then(
            self,
            url,
            Err(CallFailure::Studio(Failure::NotAvailableLive)),
            cx,
        );
    }
}

fn server_title(server: &McpServer) -> String {
    match server.kind {
        ServerKind::Core => t("fabric_studio.agents.kind_core"),
        _ => server.item_name.clone(),
    }
}

fn kind_label(kind: ServerKind) -> String {
    t(match kind {
        ServerKind::Core => "fabric_studio.agents.kind_core",
        ServerKind::Warehouse => "fabric_studio.agents.kind_warehouse",
        ServerKind::Eventhouse => "fabric_studio.agents.kind_eventhouse",
        ServerKind::DataAgent => "fabric_studio.agents.kind_data_agent",
    })
}

/// Text typed into a multi-line field.
fn area_text(area: &Entity<TextareaState>, cx: &App) -> String {
    area.read(cx).value().to_string()
}

fn padded(child: impl IntoElement) -> Div {
    div().px(s(16.0)).py(s(6.0)).child(child)
}

fn dim_text(text: String) -> Div {
    div()
        .px(s(16.0))
        .py(s(4.0))
        .max_w(s(760.0))
        .whitespace_normal()
        .text_color(Theme::text_dim())
        .child(text)
}

fn heading(text: String) -> Div {
    div()
        .px(s(16.0))
        .pt(s(14.0))
        .pb(s(4.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(Theme::text())
        .child(text)
}
