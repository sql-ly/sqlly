//! Read-only MCP tools: Fabric data agents, Fabric MCP servers, AI cost and
//! a brief for fixing T-SQL.
//!
//! Asking a data agent or calling a remote tool is not offered here: both
//! need a person's approval, which an agent cannot give.

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;
use sqlly_fabric::Inventory;
use sqlly_fabric::agents::sample;
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_tenant;
use sqlly_intel::fabric_tsql::FabricSqlMode;

use super::{
    ReqwestFabricTransport, TokioSleeper, block_on_live, fabric_token,
    filter_inventory_by_workspace, missing_credentials_message, run_live_fabric,
};
use crate::fabric_cmd::agents::{CostArgs, agents_json, cost, fix_brief, servers_json};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricDataAgentsRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
    /// Optional workspace ID or display name filter.
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricMcpServersRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
    /// Optional workspace ID or display name filter.
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricAiCostRequest {
    /// `copilot`, `data-agent`, `ai-functions-gpt-5-mini`, `ai-functions-gpt-5.1` or `ai-functions-embedding`.
    pub feature: String,
    /// Input tokens per request.
    pub input_tokens: u64,
    /// Part of the input tokens served from cache.
    pub cached_tokens: Option<u64>,
    /// Output tokens per request.
    pub output_tokens: u64,
    /// Number of requests (default 1).
    pub requests: Option<u64>,
    /// Size of the capacity in CUs, such as 64 for an F64.
    pub capacity_cu: Option<f64>,
    /// Price of one CU for one hour. Without it no amount is given.
    pub cu_price: Option<f64>,
    /// ISO 4217 currency of `cu_price` (default `USD`).
    pub currency: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricTsqlFixBriefRequest {
    /// T-SQL that failed on Fabric or has to be moved to it.
    pub sql: String,
    /// Target Fabric SQL surface: `"warehouse"` (default) or `"sql-endpoint"`.
    pub mode: Option<String>,
}

pub async fn handle_data_agents(req: FabricDataAgentsRequest) -> Result<String, String> {
    let inventory = inventory("fabric_data_agents", req.sample, req.workspace).await?;
    text(&agents_json(&inventory))
}

pub async fn handle_mcp_servers(req: FabricMcpServersRequest) -> Result<String, String> {
    let inventory = inventory("fabric_mcp_servers", req.sample, req.workspace).await?;
    text(&servers_json(&inventory))
}

pub async fn handle_ai_cost(req: FabricAiCostRequest) -> Result<String, String> {
    text(&cost(&CostArgs {
        feature: req.feature,
        input_tokens: req.input_tokens,
        cached_tokens: req.cached_tokens.unwrap_or(0),
        output_tokens: req.output_tokens,
        requests: req.requests.unwrap_or(1),
        sql_file: None,
        rows: None,
        capacity_cu: req.capacity_cu,
        cu_price: req.cu_price,
        currency: req.currency.unwrap_or_else(|| "USD".into()),
    })?)
}

pub async fn handle_tsql_fix_brief(req: FabricTsqlFixBriefRequest) -> Result<String, String> {
    let mode = match req.mode.as_deref().map(str::trim) {
        None | Some("" | "warehouse") => FabricSqlMode::Warehouse,
        Some("sql-endpoint") => FabricSqlMode::SqlAnalyticsEndpoint,
        Some(other) => {
            return Err(format!(
                "fabric_tsql_fix_brief: unknown mode `{other}`. Use `\"warehouse\"` or `\"sql-endpoint\"`."
            ));
        }
    };
    text(&fix_brief(&req.sql, mode))
}

fn text(value: &Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

async fn inventory(
    tool: &'static str,
    use_sample: Option<bool>,
    workspace: Option<String>,
) -> Result<Inventory, String> {
    let all = if use_sample == Some(true) {
        sample::with_agents(&sample_tenant(Utc::now()).inventory)
    } else {
        if fabric_token().is_none() {
            return Err(missing_credentials_message(tool, false));
        }
        run_live_fabric(move |token| {
            block_on_live(async move {
                let transport = ReqwestFabricTransport::new()?;
                FabricClient::new(&transport, &TokioSleeper, &token)
                    .load_inventory(Utc::now())
                    .await
                    .map_err(|e| format!("{tool} failed: {e}"))
            })
        })
        .await?
    };
    Ok(
        match workspace.as_deref().filter(|w| !w.trim().is_empty()) {
            Some(ws) => filter_inventory_by_workspace(&all, ws),
            None => all,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_sample_lists_agents_and_servers() {
        let out = handle_data_agents(FabricDataAgentsRequest {
            sample: Some(true),
            workspace: None,
        })
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["dataAgents"].as_array().unwrap().len(), 2);
        let out = handle_mcp_servers(FabricMcpServersRequest {
            sample: Some(true),
            workspace: None,
        })
        .await
        .unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["servers"][0]["kind"], "core");
    }

    #[tokio::test]
    async fn the_brief_lists_known_problems() {
        let out = handle_tsql_fix_brief(FabricTsqlFixBriefRequest {
            sql: "CREATE CLUSTERED INDEX ix ON dbo.t (id);".into(),
            mode: None,
        })
        .await
        .unwrap();
        assert!(out.contains("Line 1"));
    }
}
