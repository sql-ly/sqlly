use std::sync::Arc;
use std::time::{Duration, Instant};

use chrono::Utc;
use parking_lot::Mutex;
use rmcp::{
    ErrorData as McpError, ServerHandler, ServiceExt,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{CallToolResult, ContentBlock, ServerCapabilities, ServerConfig},
    tool, tool_handler, tool_router,
    transport::stdio,
};
use sqlly_services::Services;
use sqlly_services::mcp::host::{FilePolicy, FileStore, McpHost, PolicySource};
use sqlly_services::mcp::proposals::{ProposalKind, sweep_expired};

use super::fabric;
use super::tools::{
    DescribeTableRequest, EstimateQueryRequest, FabricBpaRequest, FabricCapacityMetricsRequest,
    FabricColumnImpactRequest, FabricDeltaHistoryRequest, FabricDirectLakeRequest,
    FabricEffectiveAccessRequest, FabricFreshnessSlaRequest, FabricHotspotsRequest,
    FabricInventoryRequest, FabricLineageRequest, FabricMaintenancePlanRequest,
    FabricOneLakeFilesRequest, FabricPreflightRequest, FabricScheduleOptimizeRequest,
    FabricSearchRequest, FabricTableHealthRequest, FabricTenantAuditRequest, FabricTsqlLintRequest,
    ListTablesRequest, OpenInAppRequest, ProposalStatusRequest, ProposeWriteRequest,
    ReadonlyQueryRequest, SchemaContextRequest,
};

#[derive(Clone)]
pub struct SqllyMcp {
    host: Arc<McpHost>,
    last_activity: Arc<Mutex<Instant>>,
    #[allow(dead_code)]
    tool_router: ToolRouter<Self>,
}

impl SqllyMcp {
    fn new(host: Arc<McpHost>, last_activity: Arc<Mutex<Instant>>) -> Self {
        Self {
            host,
            last_activity,
            tool_router: Self::tool_router(),
        }
    }

    fn touch(&self) {
        *self.last_activity.lock() = Instant::now();
    }

    fn success(text: impl Into<String>) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::success(vec![ContentBlock::text(text)]))
    }

    fn tool_error(message: impl Into<String>) -> Result<CallToolResult, McpError> {
        Ok(CallToolResult::error(vec![ContentBlock::text(message)]))
    }

    fn from_result(result: Result<String, String>) -> Result<CallToolResult, McpError> {
        match result {
            Ok(text) => Self::success(text),
            Err(message) => Self::tool_error(message),
        }
    }
}

#[tool_router]
impl SqllyMcp {
    #[tool(
        description = "List the database connections SQLLY exposes to this agent (name, engine, database, environment). Production connections are listed but refused for every other tool.",
        annotations(read_only_hint = true)
    )]
    async fn list_connections(&self) -> Result<CallToolResult, McpError> {
        self.touch();
        match self.host.list_connections().await {
            Ok(rows) => {
                let text = rows
                    .into_iter()
                    .map(|row| {
                        format!(
                            "{} id={} engine={} server={} database={} environment={} production={} read_only={}",
                            row.name,
                            row.id,
                            row.engine,
                            row.server,
                            row.database.as_deref().unwrap_or("(none)"),
                            row.environment,
                            row.production,
                            row.read_only
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                Self::success(if text.is_empty() {
                    "(no connections exposed by policy)".to_string()
                } else {
                    text
                })
            }
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "List tables (schema.name) in a connection/database.",
        annotations(read_only_hint = true)
    )]
    async fn list_tables(
        &self,
        Parameters(req): Parameters<ListTablesRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self
            .host
            .list_tables(
                &req.connection,
                req.database.as_deref(),
                req.schema.as_deref(),
            )
            .await
        {
            Ok(text) => Self::success(text),
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Columns, types, and nullability for one table.",
        annotations(read_only_hint = true)
    )]
    async fn describe_table(
        &self,
        Parameters(req): Parameters<DescribeTableRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self
            .host
            .describe_table(&req.connection, req.database.as_deref(), &req.table)
            .await
        {
            Ok(text) => Self::success(text),
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Token-budgeted schema summary for prompting.",
        annotations(read_only_hint = true)
    )]
    async fn get_schema_context(
        &self,
        Parameters(req): Parameters<SchemaContextRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        let budget = req.budget.unwrap_or(2000);
        match self
            .host
            .get_schema_context(&req.connection, req.database.as_deref(), budget)
            .await
        {
            Ok(text) => Self::success(text),
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Run ONE SELECT and return up to `limit` rows as a text table. Non-SELECT SQL is refused without executing, and the database runs the SELECT in a read-only transaction that is always rolled back.",
        annotations(read_only_hint = true)
    )]
    async fn run_readonly_query(
        &self,
        Parameters(req): Parameters<ReadonlyQueryRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self
            .host
            .run_readonly_query(
                &req.connection,
                req.database.as_deref(),
                &req.sql,
                req.limit,
                req.cell_char_limit,
            )
            .await
        {
            Ok(windowed) => {
                let mut text = format!(
                    "{}\nrows_shown={} truncated_rows={} truncated_cells={}",
                    windowed.text,
                    windowed.rows_shown,
                    windowed.truncated_rows,
                    windowed.truncated_cells
                );
                if let Some(stats) = &windowed.warehouse_stats
                    && let Ok(json) = serde_json::to_string(stats)
                {
                    text.push_str(&format!("\nwarehouse_stats={json}"));
                }
                Self::success(text)
            }
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Estimate query scan size and cost without executing (BigQuery dry-run or Snowflake zero-credit EXPLAIN USING JSON).",
        annotations(read_only_hint = true)
    )]
    async fn estimate_query(
        &self,
        Parameters(req): Parameters<EstimateQueryRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self
            .host
            .estimate_query(&req.connection, req.database.as_deref(), &req.sql)
            .await
        {
            Ok(estimate) => match serde_json::to_string_pretty(&estimate) {
                Ok(text) => Self::success(text),
                Err(err) => Self::tool_error(format!("failed to serialize estimate: {err}")),
            },
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Open a query tab in the SQLLY app for this connection, optionally pre-filled with SQL. Nothing executes."
    )]
    async fn open_in_app(
        &self,
        Parameters(req): Parameters<OpenInAppRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self.host.propose(
            ProposalKind::Open,
            &req.connection,
            req.database.as_deref(),
            req.sql.as_deref(),
        ) {
            Ok(proposal) => Self::success(format!(
                "opened in SQLLY (proposal id {}); if SQLLY is not running, start it — the request is kept for 10 minutes",
                proposal.id
            )),
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Propose a data-changing statement. It is never executed by this server: SQLLY shows the exact SQL to the user, who confirms or declines. Returns a proposal id; poll get_proposal_status.",
        annotations(destructive_hint = true)
    )]
    async fn propose_write(
        &self,
        Parameters(req): Parameters<ProposeWriteRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self.host.propose(
            ProposalKind::Write,
            &req.connection,
            req.database.as_deref(),
            Some(req.sql.as_str()),
        ) {
            Ok(proposal) => Self::success(format!(
                "pending confirmation in SQLLY — proposal id {}; poll get_proposal_status",
                proposal.id
            )),
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Status of a proposal: pending | opened | executed | rejected | expired.",
        annotations(read_only_hint = true)
    )]
    async fn get_proposal_status(
        &self,
        Parameters(req): Parameters<ProposalStatusRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        match self.host.proposal_status(req.id) {
            Ok(Some(proposal)) => {
                let note = proposal
                    .note
                    .as_deref()
                    .map(|n| format!(" note={n}"))
                    .unwrap_or_default();
                Self::success(format!("status={:?}{note}", proposal.status))
            }
            Ok(None) => Self::tool_error("proposal not found"),
            Err(message) => Self::tool_error(message),
        }
    }

    #[tool(
        description = "Read-only Microsoft Fabric inventory: list workspaces and items (JSON). Pass `sample: true` for the built-in Larkspur sample tenant, or set `FABRIC_TOKEN` for live Fabric REST.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_inventory(
        &self,
        Parameters(req): Parameters<FabricInventoryRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_inventory(req).await)
    }

    #[tool(
        description = "Read-only full-text or regex search across decoded Microsoft Fabric item definitions (Notebooks, Pipelines, Semantic Models, Reports).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_search(
        &self,
        Parameters(req): Parameters<FabricSearchRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_search(req).await)
    }

    #[tool(
        description = "Read-only Microsoft Fabric item lineage graph (JSON or Mermaid flowchart), optionally focused on upstream/downstream dependencies of one item.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_lineage(
        &self,
        Parameters(req): Parameters<FabricLineageRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_lineage(req).await)
    }

    #[tool(
        description = "Read-only Microsoft Fabric capacity and CU hotspot analysis (schedule collision storms, retry storms, runaway durations, small-file scan tax, paused capacities).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_hotspots(
        &self,
        Parameters(req): Parameters<FabricHotspotsRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_hotspots(req).await)
    }

    #[tool(
        description = "Read-only pre-promotion deployment pipeline preflight check (cross-environment GUIDs, stage diff, schema drift, shortcuts).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_preflight(
        &self,
        Parameters(req): Parameters<FabricPreflightRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_preflight(req).await)
    }

    #[tool(
        description = "Read-only Lakehouse Delta table health inspection (live files, small-file share, deletion vectors, V-Order, OPTIMIZE/VACUUM findings) from Delta logs alone.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_table_health(
        &self,
        Parameters(req): Parameters<FabricTableHealthRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_table_health(req).await)
    }

    #[tool(
        description = "Read-only Direct Lake F-SKU guardrail and DirectQuery fallback risk audit across Semantic Models and backing Delta tables.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_direct_lake(
        &self,
        Parameters(req): Parameters<FabricDirectLakeRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_direct_lake(req).await)
    }

    #[tool(
        description = "Read-only Delta table commit history and schema evolution diffs read directly from `_delta_log/*.json` at zero CU cost.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_delta_history(
        &self,
        Parameters(req): Parameters<FabricDeltaHistoryRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_delta_history(req).await)
    }

    #[tool(
        description = "Read-only T-SQL compatibility linter for Microsoft Fabric Data Warehouse (`warehouse`) and Lakehouse SQL Analytics Endpoint (`sql-endpoint`).",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_tsql_lint(
        &self,
        Parameters(req): Parameters<FabricTsqlLintRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_tsql_lint(req).await)
    }

    #[tool(
        description = "Read-only local Semantic Model Best Practice Analyzer (BPA) returning tabular model lint findings with source paths and line numbers.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_bpa(
        &self,
        Parameters(req): Parameters<FabricBpaRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_bpa(req).await)
    }

    #[tool(
        description = "Read-only report-to-lakehouse column impact analysis answering what SQL views, Semantic Model columns, DAX measures, relationships, RLS rules, and Power BI visuals break if a column is dropped or renamed.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_column_impact(
        &self,
        Parameters(req): Parameters<FabricColumnImpactRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_column_impact(req).await)
    }

    #[tool(
        description = "Read-only effective permissions simulator merging Workspace Roles, Item Shares, SQL GRANT/DENY, and OneLake Data Access Roles with group provenance.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_effective_access(
        &self,
        Parameters(req): Parameters<FabricEffectiveAccessRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_effective_access(req).await)
    }

    #[tool(
        description = "Read-only Delta maintenance planner ranking tables by urgency and generating OPTIMIZE VORDER / VACUUM maintenance plans without executing them.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_maintenance_plan(
        &self,
        Parameters(req): Parameters<FabricMaintenancePlanRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_maintenance_plan(req).await)
    }

    #[tool(
        description = "Read-only schedule staggering optimizer proposing minimal minute offsets to flatten Fabric F-SKU CU concurrency spikes.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_schedule_optimize(
        &self,
        Parameters(req): Parameters<FabricScheduleOptimizeRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_schedule_optimize(req).await)
    }

    #[tool(
        description = "Read-only Microsoft Fabric F-SKU capacity metrics, throttling/rejection windows, right-sizing recommendation, and workspace/domain chargeback analysis.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_capacity_metrics(
        &self,
        Parameters(req): Parameters<FabricCapacityMetricsRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_capacity_metrics(req).await)
    }

    #[tool(
        description = "Read-only Lakehouse table data freshness SLA evaluator (including silent 0-row breaches) and Direct Lake to DirectQuery fallback telemetry summary.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_freshness_sla(
        &self,
        Parameters(req): Parameters<FabricFreshnessSlaRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_freshness_sla(req).await)
    }

    #[tool(
        description = "Read-only Microsoft Fabric tenant governance audit covering tenant settings baseline, stale/zero-view items, orphaned workspaces, domain/sensitivity/endorsement coverage, expiring credentials, gateway health, and BCDR posture.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_tenant_audit(
        &self,
        Parameters(req): Parameters<FabricTenantAuditRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_tenant_audit(req).await)
    }

    #[tool(
        description = "Read-only OneLake `Files/` folder and shortcut analyzer producing folder size rollups, file format counts, shortcut health diagnostics, and zero-CU DuckDB SQL snippets.",
        annotations(
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn fabric_onelake_files(
        &self,
        Parameters(req): Parameters<FabricOneLakeFilesRequest>,
    ) -> Result<CallToolResult, McpError> {
        self.touch();
        Self::from_result(fabric::handle_onelake_files(req).await)
    }
}

#[tool_handler]
impl ServerHandler for SqllyMcp {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build()).with_instructions(
            "SQLLY exposes saved database connections read-only, and the database enforces it: every query runs in a read-only transaction that is rolled back (on SQL Server, a rolled-back transaction plus a statement screen; on SQLite the session is switched to query-only; on ClickHouse, which has no transactions, only the SELECT-only screen applies; on Redis each command is checked against a read-only allowlist). Use list_connections first. Writes are proposals the user confirms inside SQLLY.",
        )
    }
}

pub async fn run(idle_override: Option<u64>) -> anyhow::Result<()> {
    let services = Services::new();
    let host = Arc::new(McpHost::new(
        services,
        Arc::new(FileStore),
        Arc::new(FilePolicy),
    ));
    let policy = FilePolicy.load();
    let idle = idle_override
        .map(|override_secs| policy.idle_timeout_secs.min(override_secs))
        .unwrap_or(policy.idle_timeout_secs)
        .max(30);

    let last_activity = Arc::new(Mutex::new(Instant::now()));
    let server = SqllyMcp::new(host, last_activity.clone());
    let running = server.serve(stdio()).await?;
    let cancel = running.cancellation_token();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let _ = sweep_expired(Utc::now());
            if last_activity.lock().elapsed() > Duration::from_secs(idle) {
                tracing::info!("idle timeout; exiting");
                cancel.cancel();
                break;
            }
        }
    });

    running.waiting().await?;
    Ok(())
}
