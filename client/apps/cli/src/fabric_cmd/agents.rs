//! `sqlly-cli fabric agents`: Fabric data agents, Fabric MCP servers and AI
//! cost.
//!
//! `ask` and `call` print what would be sent and send it only with `--yes`.
//! A tool that may change something also needs `--confirm-name`.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Subcommand};
use serde_json::{Value, json};
use sqlly_fabric::agents::approval::{Access, CallAnswer, CallPlan, NotApproved, SqlEffect};
use sqlly_fabric::agents::cost::{
    AiFeature, RATES_READ_ON, SMOOTHING_HOURS, Usage, ai_functions_in, estimate,
};
use sqlly_fabric::agents::data_agents::{data_agents, question_call, summarize};
use sqlly_fabric::agents::mcp::{McpClient, McpHttpRequest, McpTransport, ToolAnswer, ToolList};
use sqlly_fabric::agents::mcp_wire::{McpTool, parse_arguments, stream_is_answered};
use sqlly_fabric::agents::sample;
use sqlly_fabric::agents::servers::{McpServer, ServerKind, servers};
use sqlly_fabric::capacity::price::{CuPrice, PriceSource};
use sqlly_fabric::definition::decode_definition;
use sqlly_fabric::rest::{FabricClient, HttpReply};
use sqlly_fabric::sample::sample_tenant;
use sqlly_fabric::{FactSource, Inventory};
use sqlly_intel::fabric_tsql::FabricSqlMode;
use sqlly_intel::query::safety::classify_select_only_for;
use sqlly_services::fabric_ai::{convert_script_prompt, dialect_rules, findings_text};

use super::{
    CmdContext, FabricSqlModeArg, MAX_PART_BYTES, OutputFormat, ReqwestTransport, TokioSleeper,
    require_token,
};

#[derive(Args, Debug)]
pub struct AgentsArgs {
    #[command(subcommand)]
    pub command: AgentsCommand,
}

#[derive(Subcommand, Debug)]
pub enum AgentsCommand {
    /// List data agents.
    List {
        /// Only this workspace ID.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Show a data agent's state, instructions and data sources.
    Show(ItemArgs),
    /// List the Fabric MCP servers of the tenant.
    Servers {
        /// Only this workspace ID (the Core server is always listed).
        #[arg(long)]
        workspace: Option<String>,
    },
    /// List the tools of an MCP server.
    Tools(ServerArgs),
    /// Ask a published data agent a question.
    Ask {
        #[command(flatten)]
        agent: ItemArgs,
        /// The question. It is sent to Fabric and may be processed outside
        /// your capacity's region.
        #[arg(long)]
        question: String,
        /// Send it. Without this the call is only printed.
        #[arg(long)]
        yes: bool,
    },
    /// Call a tool of an MCP server.
    Call {
        #[command(flatten)]
        server: ServerArgs,
        #[arg(long)]
        tool: String,
        /// Arguments as a JSON object.
        #[arg(long, default_value = "{}")]
        arguments: String,
        /// You know this tool only reads, so `--confirm-name` is not needed.
        #[arg(long)]
        reads_only: bool,
        /// Send it. Without this the call is only printed.
        #[arg(long)]
        yes: bool,
        /// The tool's name again, for a tool that may change something.
        #[arg(long)]
        confirm_name: Option<String>,
    },
    /// Estimate what Fabric's AI features use from a capacity.
    Cost(CostArgs),
    /// Collect Fabric's T-SQL rules and the problems in a script, as a prompt
    /// for the AI assistant of your choice. Nothing is sent.
    FixBrief {
        /// The script.
        #[arg(long)]
        file: PathBuf,
        #[arg(long, value_enum, default_value = "warehouse")]
        mode: FabricSqlModeArg,
    },
}

#[derive(Args, Debug)]
pub struct ItemArgs {
    /// Workspace ID.
    #[arg(long)]
    pub workspace: String,
    /// Data agent item ID or name.
    #[arg(long)]
    pub agent: String,
}

#[derive(Args, Debug)]
pub struct ServerArgs {
    /// Workspace ID of the item. Leave out both for the Core server.
    #[arg(long, requires = "item")]
    pub workspace: Option<String>,
    /// ID or name of a warehouse, SQL analytics endpoint, KQL database or data agent.
    #[arg(long, requires = "workspace")]
    pub item: Option<String>,
}

#[derive(Args, Debug)]
pub struct CostArgs {
    /// `copilot`, `data-agent`, `ai-functions-gpt-5-mini`,
    /// `ai-functions-gpt-5.1` or `ai-functions-embedding`.
    #[arg(long, default_value = "copilot")]
    pub feature: String,
    /// Input tokens per request.
    #[arg(long, default_value_t = 2000)]
    pub input_tokens: u64,
    /// Part of the input tokens served from cache.
    #[arg(long, default_value_t = 0)]
    pub cached_tokens: u64,
    /// Output tokens per request.
    #[arg(long, default_value_t = 500)]
    pub output_tokens: u64,
    #[arg(long, default_value_t = 1)]
    pub requests: u64,
    /// A T-SQL file whose AI functions are counted: requests become the
    /// calls written in it times `--rows`.
    #[arg(long, requires = "rows")]
    pub sql_file: Option<PathBuf>,
    /// Rows each AI function in `--sql-file` is applied to.
    #[arg(long)]
    pub rows: Option<u64>,
    /// Size of the capacity in CUs, such as 64 for an F64.
    #[arg(long)]
    pub capacity_cu: Option<f64>,
    /// Your price for one CU for one hour.
    #[arg(long)]
    pub cu_price: Option<f64>,
    #[arg(long, default_value = "USD")]
    pub currency: String,
}

pub(crate) async fn run(args: AgentsArgs, ctx: &CmdContext) -> Result<String, String> {
    if ctx.format != OutputFormat::Json {
        return Err("`fabric agents` prints JSON; leave out --format".into());
    }
    let value = match args.command {
        AgentsCommand::List { workspace } => {
            agents_json(&inventory(ctx, workspace.as_deref()).await?)
        }
        AgentsCommand::Servers { workspace } => {
            servers_json(&inventory(ctx, workspace.as_deref()).await?)
        }
        AgentsCommand::Show(item) => show(ctx, &item).await?,
        AgentsCommand::Tools(server) => {
            let server = find_server(ctx, &server).await?;
            let list = tools(ctx, &server).await?;
            json!({
                "server": server_json(&server),
                "tools": list.tools.iter().map(tool_json).collect::<Vec<_>>(),
                "unusableTools": list.dropped,
                "complete": !list.cut,
            })
        }
        AgentsCommand::Ask {
            agent,
            question,
            yes,
        } => {
            let server = find_server(
                ctx,
                &ServerArgs {
                    workspace: Some(agent.workspace),
                    item: Some(agent.agent),
                },
            )
            .await?;
            if server.kind != ServerKind::DataAgent {
                return Err("that item is not a data agent".into());
            }
            if question.trim().is_empty() {
                return Err("--question is empty".into());
            }
            let list = tools(ctx, &server).await?;
            let (tool, arguments) = question_call(&list.tools, question.trim()).ok_or(
                "this agent does not offer one tool with one text argument; use `tools` and `call`",
            )?;
            let plan =
                CallPlan::new(server, tool, arguments, Access::Write).map_err(|e| e.to_string())?;
            send(ctx, plan, yes, None).await?
        }
        AgentsCommand::Call {
            server,
            tool,
            arguments,
            reads_only,
            yes,
            confirm_name,
        } => {
            let server = find_server(ctx, &server).await?;
            let tool = tools(ctx, &server)
                .await?
                .tools
                .into_iter()
                .find(|t| t.name == tool)
                .ok_or_else(|| format!("the server has no tool `{tool}`"))?;
            let arguments = parse_arguments(&arguments).map_err(|e| e.to_string())?;
            let access = if reads_only {
                Access::Read
            } else {
                Access::Write
            };
            let plan = CallPlan::new(server, tool, arguments, access)
                .map(with_safety_check)
                .map_err(|e| e.to_string())?;
            send(ctx, plan, yes, confirm_name).await?
        }
        AgentsCommand::Cost(args) => cost(&args)?,
        AgentsCommand::FixBrief { file, mode } => fix_brief(&read_file(&file)?, mode.into()),
    };
    serde_json::to_string_pretty(&value).map_err(|e| e.to_string())
}

fn read_file(path: &std::path::Path) -> Result<String, String> {
    std::fs::read_to_string(path).map_err(|e| format!("could not read {}: {e}", path.display()))
}

/// The tenant's items, or one workspace's.
async fn inventory(ctx: &CmdContext, workspace: Option<&str>) -> Result<Inventory, String> {
    if ctx.sample {
        let mut inventory = sample::with_agents(&sample_tenant(ctx.now).inventory);
        if let Some(ws) = workspace {
            inventory.items.retain(|i| i.key.workspace_id == ws);
        }
        return Ok(inventory);
    }
    let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
    let transport = ReqwestTransport::new()?;
    let client = FabricClient::new(&transport, &TokioSleeper, &token);
    let Some(ws) = workspace else {
        return client
            .load_inventory(ctx.now)
            .await
            .map_err(|e| e.to_string());
    };
    let items = client.list_items(ws).await.map_err(|e| e.to_string())?;
    Ok(Inventory {
        workspaces: Vec::new(),
        items: items.items,
        failed_workspaces: Vec::new(),
        complete: items.complete,
        source: FactSource::FabricRest,
        observed_at: ctx.now,
    })
}

pub(crate) fn agents_json(inventory: &Inventory) -> Value {
    let agents: Vec<Value> = data_agents(inventory)
        .into_iter()
        .map(|agent| {
            json!({
                "id": agent.key.item_id,
                "name": agent.display_name,
                "description": agent.description,
                "workspaceId": agent.key.workspace_id,
                "workspace": inventory
                    .workspace(&agent.key.workspace_id)
                    .map(|w| w.display_name.clone()),
            })
        })
        .collect();
    json!({
        "dataAgents": agents,
        "complete": inventory.complete && inventory.failed_workspaces.is_empty(),
        "unreadableWorkspaces": inventory.failed_workspaces.len(),
    })
}

pub(crate) fn servers_json(inventory: &Inventory) -> Value {
    json!({
        "servers": servers(inventory).iter().map(server_json).collect::<Vec<_>>(),
        "complete": inventory.complete && inventory.failed_workspaces.is_empty(),
        "unreadableWorkspaces": inventory.failed_workspaces.len(),
    })
}

fn server_json(server: &McpServer) -> Value {
    json!({
        "kind": server.kind.id(),
        "name": server.label(),
        "workspaceId": server.item.as_ref().map(|k| k.workspace_id.clone()),
        "itemId": server.item.as_ref().map(|k| k.item_id.clone()),
        "url": server.url,
        "preview": server.kind.is_preview(),
    })
}

fn tool_json(tool: &McpTool) -> Value {
    json!({
        "name": tool.name,
        "serverSays": tool.description,
        "serverClaimsReadOnly": tool.claims_read_only,
        "required": tool.required(),
        "inputSchema": tool.input_schema,
    })
}

async fn show(ctx: &CmdContext, item: &ItemArgs) -> Result<Value, String> {
    let server = ServerArgs {
        workspace: Some(item.workspace.clone()),
        item: Some(item.agent.clone()),
    };
    let key = find_server(ctx, &server)
        .await?
        .item
        .ok_or("the sample tenant has no such data agent")?;
    let raw = if ctx.sample {
        sample::definition(&key).ok_or("the sample tenant has no such data agent")?
    } else {
        let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
        let transport = ReqwestTransport::new()?;
        FabricClient::new(&transport, &TokioSleeper, &token)
            .get_definition(&key)
            .await
            .map_err(|e| e.to_string())?
    };
    let summary = summarize(&decode_definition(&raw, MAX_PART_BYTES));
    Ok(json!({
        "id": key.item_id,
        "workspaceId": key.workspace_id,
        "published": summary.published,
        "description": summary.description,
        "instructions": summary.instructions,
        "unreadableParts": summary.unreadable,
        "sources": summary.sources.iter().map(|s| json!({
            "name": s.name,
            "type": s.source_type,
            "selected": s.selected,
            "instructions": s.instructions,
            "exampleQueries": s.example_queries,
        })).collect::<Vec<_>>(),
    }))
}

async fn find_server(ctx: &CmdContext, args: &ServerArgs) -> Result<McpServer, String> {
    let (Some(workspace), Some(item)) = (&args.workspace, &args.item) else {
        return Ok(McpServer::core());
    };
    let inventory = inventory(ctx, Some(workspace)).await?;
    let mut found: Vec<McpServer> = servers(&inventory)
        .into_iter()
        .filter(|s| {
            s.item
                .as_ref()
                .is_some_and(|k| &k.item_id == item || &s.item_name == item)
        })
        .collect();
    if found.len() > 1 {
        return Err(format!(
            "{} items are named {item}: give the item ID",
            found.len()
        ));
    }
    found
        .pop()
        .ok_or_else(|| {
            "no such item, or it has no MCP server (warehouses, SQL analytics endpoints, KQL databases and data agents do)".to_string()
        })
}

async fn tools(ctx: &CmdContext, server: &McpServer) -> Result<ToolList, String> {
    if ctx.sample {
        return Ok(sample::tools(server.kind));
    }
    let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
    let transport = McpHttp::new()?;
    McpClient::new(&transport, &TokioSleeper, &token, &server.url)
        .map_err(|e| e.to_string())?
        .list_tools()
        .await
        .map_err(|e| e.to_string())
}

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
                reason: check.reason.unwrap_or_default(),
            }
        }
    })
}

const NEEDS_QUERY_TAB: &str = "This call can change data, so it is not sent to a tool. Run the statement on a saved connection, where that connection's safety settings apply.";

/// Prints the plan, or sends it when the flags approve it.
async fn send(
    ctx: &CmdContext,
    plan: CallPlan,
    yes: bool,
    confirm_name: Option<String>,
) -> Result<Value, String> {
    let shown = plan_json(&plan);
    if !yes {
        let next = if plan.needs_query_tab() {
            NEEDS_QUERY_TAB
        } else if plan.needs_typed_name() {
            "Nothing was sent. Add --yes and --confirm-name with the tool's name to send it."
        } else {
            "Nothing was sent. Add --yes to send it."
        };
        return Ok(json!({"sent": false, "plan": shown, "next": next}));
    }
    let tool = plan.tool().name.clone();
    let kind = plan.server().kind;
    let url = plan.server().url.clone();
    let answer = match confirm_name {
        Some(name) => CallAnswer::TypedTool(name),
        None => CallAnswer::Accepted,
    };
    let call = plan.approve(&answer).map_err(|refusal| match refusal {
        NotApproved::NeedsQueryTab => NEEDS_QUERY_TAB.to_string(),
        NotApproved::ToolNameRequired => format!(
            "`{tool}` may change something: add --confirm-name {tool}, or --reads-only if you know it does not"
        ),
    })?;
    let answer = if ctx.sample {
        sample::answer(kind)
    } else {
        let token = require_token(&ctx.token, "--token", "FABRIC_TOKEN")?;
        let transport = McpHttp::new()?;
        McpClient::new(&transport, &TokioSleeper, &token, &url)
            .map_err(|e| e.to_string())?
            .call(call)
            .await
            .map_err(|e| e.to_string())?
    };
    Ok(json!({"sent": !ctx.sample, "plan": shown, "answer": answer_json(&answer)}))
}

fn plan_json(plan: &CallPlan) -> Value {
    json!({
        "server": server_json(plan.server()),
        "tool": plan.tool().name,
        "arguments": plan.arguments_text(),
        "mayChangeData": plan.access() == Access::Write,
        "sqlCheck": match plan.sql_effect() {
            Some(SqlEffect::SelectOnly) if plan.server().kind == ServerKind::Eventhouse => {
                json!("reads only")
            }
            Some(SqlEffect::SelectOnly) => json!("SELECT only"),
            Some(SqlEffect::Changes { reason }) => json!(reason),
            None => Value::Null,
        },
    })
}

fn answer_json(answer: &ToolAnswer) -> Value {
    json!({
        "note": "Text from the server. Check it before you act on it.",
        "failed": answer.is_error,
        "text": answer.text,
        "omittedParts": answer.omitted,
        "shortened": answer.cut,
    })
}

pub(crate) fn cost(args: &CostArgs) -> Result<Value, String> {
    let feature = AiFeature::from_id(&args.feature).ok_or_else(|| {
        let known: Vec<&str> = AiFeature::ALL.iter().map(|f| f.id()).collect();
        format!(
            "unknown feature `{}`; use one of {}",
            args.feature,
            known.join(", ")
        )
    })?;
    for number in [args.capacity_cu, args.cu_price].into_iter().flatten() {
        if !number.is_finite() || number < 0.0 {
            return Err("--capacity-cu and --cu-price must be positive numbers".into());
        }
    }
    let mut requests = args.requests;
    let mut functions = Vec::new();
    if let Some(path) = &args.sql_file {
        functions = ai_functions_in(&read_file(path)?);
        let calls: usize = functions.iter().map(|(_, n)| n).sum();
        requests = (calls as u64).saturating_mul(args.rows.unwrap_or(0));
    }
    let price = args.cu_price.map(|per_cu_hour| CuPrice {
        per_cu_hour,
        currency: args.currency.clone(),
        region: String::new(),
        source: PriceSource::Entered,
    });
    let usage = Usage {
        input_tokens: args.input_tokens,
        cached_tokens: args.cached_tokens,
        output_tokens: args.output_tokens,
        requests,
    };
    let result = estimate(feature, usage, args.capacity_cu, price.as_ref());
    let rate = feature.rate();
    let mut notes = vec![
        "An estimate. The Capacity Metrics app shows what was used.".to_string(),
        "The amount is a share of a capacity you already pay for, not an extra charge.".to_string(),
    ];
    if feature.runs_billed_queries() {
        notes.push("Queries that run alongside are billed separately and are not included.".into());
    }
    if args.sql_file.is_some() {
        notes.push("Microsoft does not document which model the T-SQL AI functions use; the chosen feature's rate is an assumption.".into());
    }
    Ok(json!({
        "feature": feature.id(),
        "requests": requests,
        "aiFunctions": functions.iter().map(|(name, calls)| json!({
            "name": name, "calls": calls
        })).collect::<Vec<_>>(),
        "cuSeconds": result.cu_seconds,
        "cuSpreadOverHours": SMOOTHING_HOURS,
        "smoothedCu": result.smoothed_cu,
        "shareOfCapacity": result.capacity_share,
        "amount": result.amount.as_ref().map(|(amount, _)| *amount),
        "currency": result.amount.as_ref().map(|(_, currency)| currency.clone()),
        "cuSecondsPer1000Tokens": {
            "input": rate.input,
            "cachedInput": rate.cached_input,
            "output": rate.output,
        },
        "metricsOperation": rate.operation,
        "ratesSource": rate.source,
        "ratesReadOn": RATES_READ_ON,
        "notes": notes,
    }))
}

pub(crate) fn fix_brief(sql: &str, mode: FabricSqlMode) -> Value {
    json!({
        "rules": dialect_rules(mode),
        "problems": findings_text(mode, sql),
        "prompt": convert_script_prompt(mode, sql),
        "note": "SQLly sent nothing. Check rewritten SQL before you run it.",
    })
}

/// POSTs to an MCP server. Redirects are not followed, so the token stays
/// with the host the client checked.
struct McpHttp {
    client: reqwest::Client,
}

impl McpHttp {
    fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent("sqlly-cli")
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait(?Send)]
impl McpTransport for McpHttp {
    async fn post(&self, req: &McpHttpRequest, bearer: &str) -> Result<HttpReply, String> {
        let mut builder = self
            .client
            .post(&req.url)
            .timeout(Duration::from_secs(req.timeout_secs))
            .bearer_auth(bearer)
            .body(req.body.clone());
        for (name, value) in &req.headers {
            builder = builder.header(name, value);
        }
        let mut response = builder
            .send()
            .await
            .map_err(|e| e.without_url().to_string())?;
        let status = response.status().as_u16();
        let headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let is_stream = headers.iter().any(|(name, value)| {
            name.eq_ignore_ascii_case("content-type")
                && value.to_ascii_lowercase().contains("text/event-stream")
        });
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            body.extend_from_slice(&chunk);
            if body.len() as u64 > req.max_body_bytes {
                return Err("the reply is too large".into());
            }
            if is_stream
                && body.ends_with(b"\n")
                && req
                    .id
                    .is_some_and(|id| stream_is_answered(&String::from_utf8_lossy(&body), id))
            {
                break;
            }
        }
        Ok(HttpReply {
            status,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> CmdContext {
        CmdContext {
            sample: true,
            token: None,
            onelake_token: None,
            format: OutputFormat::Json,
            now: chrono::Utc::now(),
        }
    }

    async fn output(command: AgentsCommand) -> Result<Value, String> {
        run(AgentsArgs { command }, &ctx())
            .await
            .map(|text| serde_json::from_str(&text).unwrap())
    }

    async fn sample_server(kind: ServerKind) -> ServerArgs {
        let inventory = inventory(&ctx(), None).await.unwrap();
        let key = servers(&inventory)
            .into_iter()
            .find(|s| s.kind == kind)
            .and_then(|s| s.item)
            .unwrap();
        ServerArgs {
            workspace: Some(key.workspace_id),
            item: Some(key.item_id),
        }
    }

    fn call(server: ServerArgs, sql: &str, yes: bool, name: Option<&str>) -> AgentsCommand {
        AgentsCommand::Call {
            server,
            tool: "executeSQL".into(),
            arguments: json!({"query": sql}).to_string(),
            reads_only: true,
            yes,
            confirm_name: name.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn a_call_is_only_printed_without_yes() {
        let server = sample_server(ServerKind::Warehouse).await;
        let out = output(call(server, "SELECT 1", false, None)).await.unwrap();
        assert_eq!(out["sent"], false);
        assert!(out.get("answer").is_none());
        assert_eq!(out["plan"]["sqlCheck"], "SELECT only");
    }

    #[tokio::test]
    async fn sql_that_changes_data_is_not_sent_whatever_the_flags_say() {
        for name in [None, Some("executeSQL")] {
            let server = sample_server(ServerKind::Warehouse).await;
            let sent = output(call(server, "DELETE FROM t", true, name)).await;
            assert_eq!(sent, Err(NEEDS_QUERY_TAB.to_string()));
        }
        let server = sample_server(ServerKind::Warehouse).await;
        let out = output(call(server, "DELETE FROM t", false, None))
            .await
            .unwrap();
        assert_eq!(out["plan"]["mayChangeData"], true);
        assert_eq!(out["next"], NEEDS_QUERY_TAB);
    }

    #[tokio::test]
    async fn kql_that_changes_data_is_not_sent_whatever_the_flags_say() {
        let send = async |kql: &str| {
            let server = sample_server(ServerKind::Eventhouse).await;
            let mut command = call(server, kql, true, Some("execute_query"));
            if let AgentsCommand::Call { tool, .. } = &mut command {
                *tool = "execute_query".into();
            }
            output(command).await
        };
        assert!(send("Orders | count").await.is_ok());
        assert!(send(".show tables").await.is_ok());
        for kql in [
            ".drop table t",
            "print 1 | evaluate sql_request('Server=s', 'UPDATE t SET a = 1')",
            "set request_external_table_disabled = false; T",
            "print 1 // a\r.drop table t",
            "print 1 // a\u{2028}.drop table t",
        ] {
            assert_eq!(send(kql).await, Err(NEEDS_QUERY_TAB.to_string()), "{kql:?}");
        }
    }

    #[test]
    fn cost_names_its_source_and_rejects_unknown_features() {
        let mut args = CostArgs {
            feature: "copilot".into(),
            input_tokens: 2_000,
            cached_tokens: 0,
            output_tokens: 500,
            requests: 1,
            sql_file: None,
            rows: None,
            capacity_cu: None,
            cu_price: None,
            currency: "USD".into(),
        };
        let out = cost(&args).unwrap();
        assert_eq!(out["cuSeconds"], 400.0);
        assert_eq!(out["amount"], Value::Null);
        assert!(
            out["ratesSource"]
                .as_str()
                .unwrap()
                .starts_with("https://learn.microsoft.com/")
        );
        args.feature = "magic".into();
        assert!(cost(&args).is_err());
    }
}
