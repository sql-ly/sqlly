//! Read-only Microsoft Fabric inspection commands for `sqlly-cli`.
//!
//! Uses `sqlly-fabric` directly so CI pipelines, scripts, and terminal users
//! can inventory workspaces, check Delta table health (including V2 UUID
//! checkpoints and `_sidecars`), inspect Git integration status, browse
//! OneLake `Files/`, list capacities/folders/shortcuts, and export reports in
//! JSON, CSV, Markdown, or Mermaid format.

use std::collections::BTreeMap;

use chrono::Utc;
use clap::{Args, Subcommand, ValueEnum};
use sqlly_fabric::cross_env::{EnvIndex, FindingKind, workspace_envs};
use sqlly_fabric::definition::{DecodedDefinition, decode_definition};

const MAX_PART_BYTES: usize = 8 * 1024 * 1024;
use sqlly_fabric::delta_log::LogLimits;
use sqlly_fabric::direct_lake::{
    audit_direct_lake, direct_lake_to_csv, direct_lake_to_json, direct_lake_to_markdown,
};
use sqlly_fabric::evidence::declared_edges;
use sqlly_fabric::hotspots::{
    HotspotInput, analyze_hotspots, hotspots_to_csv, hotspots_to_json, hotspots_to_markdown,
};
use sqlly_fabric::insights::{
    active_requests_sql, exec_requests_history_sql, frequently_run_queries_sql,
    kql_ingestion_failures, kql_recent_queries, kql_table_details, long_running_queries_sql,
};
use sqlly_fabric::lineage::LineageGraph;
use sqlly_fabric::onelake::{BinaryReply, OneLakeClient, OneLakeTransport};
use sqlly_fabric::preflight::{
    PreflightInput, preflight_to_csv, preflight_to_json, preflight_to_markdown, run_preflight,
};
use sqlly_fabric::rest::{FabricClient, FabricTransport, HttpReply, HttpRequest, Method, Sleeper};
use sqlly_fabric::sample::{sample_schedules, sample_tenant};
use sqlly_fabric::sample_delta::sample_lakehouse_logs;
use sqlly_fabric::schedules::schedule_job_types;
use sqlly_fabric::search::{
    SearchQuery, search_definitions, search_to_csv, search_to_json, search_to_markdown,
};
use sqlly_fabric::surface_export::{
    lineage_to_json, lineage_to_mermaid, schedules_to_csv, schedules_to_json, table_health_to_json,
};
use sqlly_fabric::time_travel::{
    delta_history_to_csv, delta_history_to_json, delta_history_to_markdown, preview_onelake_file,
    read_delta_history,
};
use sqlly_fabric::workspace_meta::{
    Capacity, Shortcut, WorkspaceFolder, list_onelake_files, normalize_files_path,
};
use sqlly_fabric::{FactSource, Inventory, Item, ItemType, ResourceKey};

#[derive(Args, Debug)]
pub struct FabricArgs {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    #[arg(long, global = true)]
    pub sample: bool,

    /// Entra bearer token for https://api.fabric.microsoft.com (or set FABRIC_TOKEN).
    #[arg(long, global = true)]
    pub token: Option<String>,

    /// Entra bearer token for https://storage.azure.com (OneLake; or set ONELAKE_TOKEN).
    #[arg(long, global = true)]
    pub onelake_token: Option<String>,

    /// Output format.
    #[arg(long, value_enum, default_value = "json", global = true)]
    pub format: OutputFormat,

    #[command(subcommand)]
    pub command: FabricSubcommand,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum OutputFormat {
    Json,
    Csv,
    Markdown,
    Mermaid,
}

#[derive(Subcommand, Debug)]
pub enum FabricSubcommand {
    /// List accessible Fabric workspaces and items.
    Inventory {
        /// Optional workspace ID to limit item listing.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// List Fabric capacities visible to the signed-in identity.
    Capacities,
    /// List folders inside a workspace.
    Folders {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
    },
    /// Show Git integration connection and pending change status for a workspace.
    GitStatus {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
    },
    /// List OneLake shortcuts attached to a Lakehouse or item.
    Shortcuts {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
        /// Item ID.
        #[arg(long)]
        item: String,
    },
    /// List files and directories under a Lakehouse's OneLake `Files/` folder.
    Files {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
        /// Lakehouse item ID.
        #[arg(long)]
        item: String,
        /// Optional sub-path under `Files/` (e.g. `raw/orders`).
        #[arg(long, default_value = "")]
        path: String,
    },
    /// Inspect Delta table health (V1 & V2 checkpoints, `_sidecars`, small files, DVs, vacuum).
    TableHealth {
        /// Workspace ID (required for live mode).
        #[arg(long)]
        workspace: Option<String>,
        /// Lakehouse item ID (required for live mode).
        #[arg(long)]
        lakehouse: Option<String>,
    },
    /// Export workspace lineage (JSON or Mermaid graph).
    Lineage,
    /// List scheduled jobs and upcoming run times (sample mode or live).
    Schedules {
        /// Optional workspace ID filter.
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Scan definitions for cross-environment (Dev/Test/Prod) workspace/item references.
    CrossEnv,
    /// Print ready-to-run Fabric Warehouse / SQL Analytics Endpoint / Eventhouse KQL insight queries.
    Insights {
        /// Target query set: `sql` (Warehouse/SQL Endpoint) or `kql` (Eventhouse/KQL Database).
        #[arg(long, default_value = "sql")]
        kind: String,
    },
    /// Full-text or regex search across decoded Fabric item definitions (Notebooks, Pipelines, TMDL, Mashup, Copy Jobs).
    Search {
        /// Literal text or regular expression to search for.
        #[arg(long)]
        query: String,
        /// Treat `--query` as a regular expression.
        #[arg(long)]
        regex: bool,
        /// Match case sensitively.
        #[arg(long)]
        case_sensitive: bool,
        /// Restrict search to a single workspace ID.
        #[arg(long)]
        workspace: Option<String>,
        /// Restrict search to an environment (`dev`, `test`, `prod`).
        #[arg(long)]
        env: Option<String>,
        /// Restrict search to an item type (e.g. `Notebook`, `DataPipeline`, `SemanticModel`).
        #[arg(long, rename_all = "kebab-case")]
        item_type: Option<String>,
        /// Maximum number of matches to return.
        #[arg(long, default_value_t = 500)]
        max_matches: usize,
    },
    /// Analyze Fabric capacity & CU hotspots (schedule storms, retry storms, runaway jobs, small-file tax, paused capacities).
    Hotspots,
    /// Read zero-CU Delta commit history and schema evolution directly from `_delta_log/*.json`.
    DeltaHistory {
        /// Workspace ID (required for live mode).
        #[arg(long)]
        workspace: Option<String>,
        /// Lakehouse item ID (required for live mode).
        #[arg(long)]
        lakehouse: Option<String>,
        /// Delta table name (e.g. `orders` or `dbo/orders`).
        #[arg(long, default_value = "orders")]
        table: String,
        /// Maximum commits to read.
        #[arg(long, default_value_t = 50)]
        max_commits: usize,
    },
    /// Preview a Parquet, CSV, JSONL, JSON, or text file from OneLake `Files/` at zero CU cost.
    FilePreview {
        /// Workspace ID.
        #[arg(long)]
        workspace: String,
        /// Lakehouse item ID.
        #[arg(long)]
        item: String,
        /// Path relative to `Files/` (e.g. `raw/orders.parquet`).
        #[arg(long)]
        path: String,
        /// Maximum rows to return.
        #[arg(long, default_value_t = 50)]
        max_rows: usize,
    },
    /// Run a pre-promotion release gate across Deployment Pipeline stages (CI-friendly exit codes).
    Preflight {
        /// Source stage display name (e.g. `Development`).
        #[arg(long, default_value = "Development")]
        from: String,
        /// Target stage display name (e.g. `Production`).
        #[arg(long, default_value = "Production")]
        to: String,
        /// Fail command with non-zero exit code on `error` (default) or `warn`.
        #[arg(long, default_value = "error")]
        fail_on: String,
    },
    /// Audit Semantic Models for Direct Lake F-SKU guardrails and DirectQuery fallback risks.
    DirectLake {
        /// Fabric capacity SKU to evaluate against (e.g. `F2`, `F8`, `F32`, `F64`, `F128`).
        #[arg(long, default_value = "F64")]
        sku: String,
    },
}

struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent("sqlly-cli")
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait(?Send)]
impl FabricTransport for ReqwestTransport {
    async fn send(&self, req: &HttpRequest, bearer: &str) -> Result<HttpReply, String> {
        let method = match req.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
        };
        let mut builder = self
            .client
            .request(method, &req.url)
            .bearer_auth(bearer)
            .header("Accept", "application/json");
        if let Some(body) = &req.body {
            builder = builder
                .header("Content-Type", "application/json")
                .body(body.clone());
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| format!("HTTP request failed: {e}"))?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_string(), val.to_string()))
            })
            .collect();
        let body = resp
            .text()
            .await
            .map_err(|e| format!("failed reading HTTP body: {e}"))?;
        Ok(HttpReply {
            status,
            headers,
            body,
        })
    }
}

#[async_trait::async_trait(?Send)]
impl OneLakeTransport for ReqwestTransport {
    async fn get(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
    ) -> Result<BinaryReply, String> {
        let mut builder = self
            .client
            .get(url)
            .bearer_auth(bearer)
            .header("x-ms-version", "2023-11-03");
        if let Some((start, end)) = range {
            builder = builder.header("Range", format!("bytes={start}-{end}"));
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| format!("OneLake request failed: {e}"))?;
        let status = resp.status().as_u16();
        let headers = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_string(), val.to_string()))
            })
            .collect();
        let body = resp
            .bytes()
            .await
            .map_err(|e| format!("failed reading OneLake body: {e}"))?
            .to_vec();
        Ok(BinaryReply {
            status,
            headers,
            body,
        })
    }
}

struct TokioSleeper;

#[async_trait::async_trait(?Send)]
impl Sleeper for TokioSleeper {
    async fn sleep_secs(&self, secs: u64) {
        tokio::time::sleep(std::time::Duration::from_secs(secs)).await;
    }
}

fn require_token(token: &Option<String>, flag: &str, env_var: &str) -> Result<String, String> {
    if let Some(t) = token
        && !t.trim().is_empty()
    {
        return Ok(t.clone());
    }
    if let Ok(t) = std::env::var(env_var)
        && !t.trim().is_empty()
    {
        return Ok(t);
    }
    Err(format!(
        "missing bearer token: pass {flag}, set {env_var}, or pass --sample to run against the built-in Larkspur sample tenant"
    ))
}

pub async fn run(args: FabricArgs) -> i32 {
    let local = tokio::task::LocalSet::new();
    match local.run_until(run_async(args)).await {
        Ok(output) => {
            println!("{output}");
            0
        }
        Err(err) => {
            eprintln!("error: {err}");
            1
        }
    }
}

async fn run_async(args: FabricArgs) -> Result<String, String> {
    let now = Utc::now();
    match args.command {
        FabricSubcommand::Inventory { workspace } => {
            let inv = if args.sample {
                sample_tenant(now).inventory
            } else {
                let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let sleeper = TokioSleeper;
                let client = FabricClient::new(&transport, &sleeper, &bearer);
                if let Some(ws_id) = workspace {
                    let ws_list = client.list_workspaces().await.map_err(|e| e.to_string())?;
                    let target: Vec<_> = ws_list
                        .items
                        .into_iter()
                        .filter(|w| w.id.eq_ignore_ascii_case(&ws_id))
                        .collect();
                    let mut items = Vec::new();
                    let mut complete = ws_list.complete;
                    for ws in &target {
                        let ws_items =
                            client.list_items(&ws.id).await.map_err(|e| e.to_string())?;
                        complete &= ws_items.complete;
                        items.extend(ws_items.items);
                    }
                    Inventory {
                        workspaces: target,
                        items,
                        failed_workspaces: Vec::new(),
                        complete,
                        source: FactSource::FabricRest,
                        observed_at: now,
                    }
                } else {
                    client
                        .load_inventory(now)
                        .await
                        .map_err(|e| e.to_string())?
                }
            };
            serde_json::to_string_pretty(&inv).map_err(|e| e.to_string())
        }

        FabricSubcommand::Capacities => {
            if args.sample {
                let sample = vec![Capacity {
                    id: "cap-f64-westus".into(),
                    display_name: "Larkspur-F64-WestUS".into(),
                    sku: "F64".into(),
                    region: "West US 2".into(),
                    state: "Active".into(),
                }];
                return serde_json::to_string_pretty(&sample).map_err(|e| e.to_string());
            }
            let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
            let transport = ReqwestTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &bearer);
            let caps = client.list_capacities().await.map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&caps.items).map_err(|e| e.to_string())
        }

        FabricSubcommand::Folders { workspace } => {
            if args.sample {
                let sample = vec![
                    WorkspaceFolder {
                        id: "fld-bronze".into(),
                        display_name: "Bronze".into(),
                        workspace_id: workspace.clone(),
                        parent_folder_id: None,
                    },
                    WorkspaceFolder {
                        id: "fld-silver".into(),
                        display_name: "Silver".into(),
                        workspace_id: workspace,
                        parent_folder_id: None,
                    },
                ];
                return serde_json::to_string_pretty(&sample).map_err(|e| e.to_string());
            }
            let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
            let transport = ReqwestTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &bearer);
            let folders = client
                .list_folders(&workspace)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&folders.items).map_err(|e| e.to_string())
        }

        FabricSubcommand::GitStatus { workspace } => {
            if args.sample {
                let payload = serde_json::json!({
                    "workspaceId": workspace,
                    "connection": {
                        "gitConnectionState": "ConnectedAndInitialized",
                        "gitProviderDetails": {
                            "organizationName": "larkspur-data",
                            "projectName": "fabric-platform",
                            "gitProviderType": "AzureDevOps",
                            "repositoryName": "sales-lakehouse",
                            "branchName": "main",
                            "directoryName": "/workspace"
                        }
                    },
                    "status": {
                        "workspaceHead": "9f2c1ab",
                        "remoteCommitHash": "9f2c1ab",
                        "changes": []
                    }
                });
                return serde_json::to_string_pretty(&payload).map_err(|e| e.to_string());
            }
            let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
            let transport = ReqwestTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &bearer);
            let conn = client
                .get_git_connection(&workspace)
                .await
                .map_err(|e| e.to_string())?;
            let status = client
                .get_git_status(&workspace)
                .await
                .map_err(|e| e.to_string())?;
            let payload = serde_json::json!({
                "workspaceId": workspace,
                "connection": conn,
                "status": status,
            });
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
        }

        FabricSubcommand::Shortcuts { workspace, item } => {
            if args.sample {
                let sample = vec![Shortcut {
                    name: "ext_erp_orders".into(),
                    path: "Tables".into(),
                    target_kind: "oneLake".into(),
                    target_summary: "ws-erp/lh-erp/Tables/orders".into(),
                }];
                return serde_json::to_string_pretty(&sample).map_err(|e| e.to_string());
            }
            let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
            let transport = ReqwestTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &bearer);
            let shortcuts = client
                .list_shortcuts(&workspace, &item)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&shortcuts.items).map_err(|e| e.to_string())
        }

        FabricSubcommand::Files {
            workspace,
            item,
            path,
        } => {
            let norm = normalize_files_path(&path).map_err(|e| e.to_string())?;
            if args.sample {
                let payload = serde_json::json!({
                    "workspaceId": workspace,
                    "itemId": item,
                    "path": norm,
                    "entries": [
                        { "path": "Files/raw/orders_2026_12.parquet", "isDirectory": false, "size": 4829104 },
                        { "path": "Files/landing/customers.csv", "isDirectory": false, "size": 124928 }
                    ]
                });
                return serde_json::to_string_pretty(&payload).map_err(|e| e.to_string());
            }
            let bearer = require_token(&args.onelake_token, "--onelake-token", "ONELAKE_TOKEN")?;
            let transport = ReqwestTransport::new()?;
            let key = ResourceKey {
                workspace_id: workspace.clone(),
                item_id: item.clone(),
            };
            let client = OneLakeClient::new(&transport, &bearer, key);
            let listing = list_onelake_files(&client, &path)
                .await
                .map_err(|e| e.to_string())?;
            let entries: Vec<_> = listing
                .entries
                .iter()
                .map(|e| {
                    serde_json::json!({
                        "path": e.path,
                        "isDirectory": e.is_dir,
                        "size": e.size,
                        "lastModified": e.last_modified,
                    })
                })
                .collect();
            let payload = serde_json::json!({
                "workspaceId": workspace,
                "itemId": item,
                "path": norm,
                "complete": listing.complete,
                "entries": entries,
            });
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
        }

        FabricSubcommand::TableHealth {
            workspace,
            lakehouse,
        } => {
            let (health, lh_name) = if args.sample {
                let sample = sample_tenant(now);
                let lhs: Vec<&Item> = sample
                    .inventory
                    .items
                    .iter()
                    .filter(|i| matches!(i.item_type, ItemType::Lakehouse))
                    .collect();
                let gold = lhs
                    .first()
                    .ok_or_else(|| "no lakehouse in sample tenant".to_string())?;
                let silver = lhs.get(1).copied().unwrap_or(gold);
                let bronze = lhs.get(2).copied().unwrap_or(gold);
                let logs = sample_lakehouse_logs(
                    now,
                    gold.key.clone(),
                    silver.key.clone(),
                    bronze.key.clone(),
                );
                let (key, store) = &logs[0];
                let h = sqlly_fabric::table_health::read_lakehouse(
                    store,
                    key.clone(),
                    &LogLimits::default(),
                    4,
                    now,
                    FactSource::SampleData,
                    |_, _| {},
                )
                .await
                .map_err(|e| e.to_string())?;
                (h, gold.display_name.clone())
            } else {
                let ws =
                    workspace.ok_or_else(|| "--workspace is required in live mode".to_string())?;
                let lh =
                    lakehouse.ok_or_else(|| "--lakehouse is required in live mode".to_string())?;
                let bearer =
                    require_token(&args.onelake_token, "--onelake-token", "ONELAKE_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let key = ResourceKey {
                    workspace_id: ws,
                    item_id: lh.clone(),
                };
                let client = OneLakeClient::new(&transport, &bearer, key.clone());
                let h = sqlly_fabric::table_health::read_lakehouse(
                    &client,
                    key,
                    &LogLimits::default(),
                    4,
                    now,
                    FactSource::FabricRest,
                    |_, _| {},
                )
                .await
                .map_err(|e| e.to_string())?;
                (h, lh)
            };
            match args.format {
                OutputFormat::Csv => Ok(sqlly_fabric::table_health::to_csv(&health, &lh_name)),
                OutputFormat::Markdown => {
                    Ok(sqlly_fabric::table_health::to_markdown(&health, &lh_name))
                }
                OutputFormat::Json | OutputFormat::Mermaid => {
                    Ok(table_health_to_json(&health, &lh_name))
                }
            }
        }

        FabricSubcommand::Lineage => {
            let (inv, graph) = if args.sample {
                let sample = sample_tenant(now);
                let decoded: Vec<(ResourceKey, DecodedDefinition)> = sample
                    .definitions
                    .iter()
                    .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
                    .collect();
                let def_refs: Vec<(ResourceKey, &DecodedDefinition)> =
                    decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
                let mut edges = sample.declared_edges.clone();
                edges.extend(declared_edges(&sample.inventory.items, &def_refs, now));
                let mut graph = LineageGraph::new();
                graph.add_edges(edges);
                (sample.inventory, graph)
            } else {
                let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let sleeper = TokioSleeper;
                let client = FabricClient::new(&transport, &sleeper, &bearer);
                let inv = client
                    .load_inventory(now)
                    .await
                    .map_err(|e| e.to_string())?;
                let graph = LineageGraph::new();
                (inv, graph)
            };
            match args.format {
                OutputFormat::Mermaid => Ok(lineage_to_mermaid(&graph, &inv)),
                OutputFormat::Json | OutputFormat::Csv | OutputFormat::Markdown => {
                    Ok(lineage_to_json(&graph, &inv))
                }
            }
        }

        FabricSubcommand::Schedules { workspace } => {
            let (inv, items) = if args.sample {
                let sample = sample_tenant(now);
                let mut scheds = sample_schedules(now);
                if let Some(ws) = workspace {
                    scheds.retain(|s| s.item.workspace_id.eq_ignore_ascii_case(&ws));
                }
                (sample.inventory, scheds)
            } else {
                let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let sleeper = TokioSleeper;
                let client = FabricClient::new(&transport, &sleeper, &bearer);
                let inv = client
                    .load_inventory(now)
                    .await
                    .map_err(|e| e.to_string())?;
                let mut targets: Vec<&Item> = inv
                    .items
                    .iter()
                    .filter(|i| !schedule_job_types(&i.item_type).is_empty())
                    .collect();
                if let Some(ws) = workspace {
                    targets.retain(|i| i.key.workspace_id.eq_ignore_ascii_case(&ws));
                }
                let mut scheds = Vec::new();
                for item in targets {
                    for jt in schedule_job_types(&item.item_type) {
                        if let Ok(list) = client.list_item_schedules(&item.key, jt).await {
                            scheds.extend(list.items);
                        }
                    }
                }
                (inv, scheds)
            };
            match args.format {
                OutputFormat::Csv => Ok(schedules_to_csv(&items, &inv)),
                OutputFormat::Json | OutputFormat::Markdown | OutputFormat::Mermaid => {
                    Ok(schedules_to_json(&items, &inv))
                }
            }
        }

        FabricSubcommand::CrossEnv => {
            if !args.sample {
                return Err(
                    "cross-env scanning from CLI currently requires --sample (or use Fabric Studio UI for live definition sweeps)"
                        .into(),
                );
            }
            let sample = sample_tenant(now);
            let stages = BTreeMap::new();
            let envs = workspace_envs(&sample.inventory.workspaces, &stages);
            let index = EnvIndex::new(&sample.inventory.items, &sample.inventory.workspaces, &envs);
            let decoded: Vec<(ResourceKey, DecodedDefinition)> = sample
                .definitions
                .iter()
                .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
                .collect();
            let def_refs: Vec<(ResourceKey, &DecodedDefinition)> =
                decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
            let findings = index.scan_definitions(&def_refs);
            let payload: Vec<_> = findings
                .iter()
                .map(|f| {
                    let kind = match &f.kind {
                        FindingKind::CrossEnvironment { target } => serde_json::json!({
                            "type": "crossEnvironment",
                            "targetWorkspaceId": target.workspace_id,
                            "targetItemId": target.item_id,
                        }),
                        other => serde_json::json!({ "type": format!("{other:?}") }),
                    };
                    serde_json::json!({
                        "ownerWorkspaceId": f.owner.workspace_id,
                        "ownerItemId": f.owner.item_id,
                        "part": f.part_path,
                        "referencedId": f.id,
                        "kind": kind,
                    })
                })
                .collect();
            serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
        }

        FabricSubcommand::Insights { kind } => {
            if kind.eq_ignore_ascii_case("kql") {
                let payload = serde_json::json!({
                    "recentQueries": kql_recent_queries(25),
                    "ingestionFailures": kql_ingestion_failures(25),
                    "tableDetails": kql_table_details(),
                });
                serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
            } else {
                let payload = serde_json::json!({
                    "recentQueries": exec_requests_history_sql(25, 24),
                    "longRunningQueries": long_running_queries_sql(25),
                    "frequentlyRunQueries": frequently_run_queries_sql(25),
                    "activeRequests": active_requests_sql(25),
                });
                serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
            }
        }

        FabricSubcommand::Search {
            query,
            regex,
            case_sensitive,
            workspace,
            env,
            item_type,
            max_matches,
        } => {
            let (inv, decoded) = if args.sample {
                let sample = sample_tenant(now);
                let defs: Vec<(ResourceKey, DecodedDefinition)> = sample
                    .definitions
                    .iter()
                    .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
                    .collect();
                (sample.inventory, defs)
            } else {
                return Err(
                    "live tenant-wide definition search is available in Fabric Studio UI; pass --sample to test CLI search output"
                        .into(),
                );
            };
            let env_filter = env
                .as_deref()
                .and_then(|e| match e.to_ascii_lowercase().as_str() {
                    "dev" | "development" => Some(sqlly_fabric::Environment::Dev),
                    "test" | "uat" | "qa" | "staging" => Some(sqlly_fabric::Environment::Test),
                    "prod" | "production" => Some(sqlly_fabric::Environment::Prod),
                    _ => None,
                });
            let mut q = SearchQuery::literal(query);
            q.regex = regex;
            q.case_sensitive = case_sensitive;
            q.workspace_id = workspace;
            q.environment = env_filter;
            q.item_types = item_type
                .map(|t| vec![ItemType::from_api(&t)])
                .unwrap_or_default();
            q.max_total_matches = max_matches;
            let report = search_definitions(&inv, &decoded, &q)?;
            match args.format {
                OutputFormat::Csv => Ok(search_to_csv(&report)),
                OutputFormat::Markdown => Ok(search_to_markdown(&report)),
                OutputFormat::Json | OutputFormat::Mermaid => {
                    search_to_json(&report).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::Hotspots => {
            if !args.sample {
                return Err(
                    "CLI hotspots currently requires --sample (or use Fabric Studio UI for live capacity/schedule/run sweeps)"
                        .into(),
                );
            }
            let sample = sample_tenant(now);
            let schedules = sample_schedules(now);
            let mut store = sqlly_fabric::run_history::RunHistory::default();
            store.merge(
                &sample.jobs,
                &[],
                |k| {
                    let item_name = sample
                        .inventory
                        .items
                        .iter()
                        .find(|i| &i.key == k)
                        .map(|i| i.display_name.clone());
                    let ws_name = sample
                        .inventory
                        .workspaces
                        .iter()
                        .find(|w| w.id == k.workspace_id)
                        .map(|w| w.display_name.clone());
                    (item_name, ws_name)
                },
                now,
            );
            let lhs: Vec<&Item> = sample
                .inventory
                .items
                .iter()
                .filter(|i| matches!(i.item_type, ItemType::Lakehouse))
                .collect();
            let mut table_health = Vec::new();
            if let Some(gold) = lhs.first() {
                let silver = lhs.get(1).copied().unwrap_or(gold);
                let bronze = lhs.get(2).copied().unwrap_or(gold);
                for (key, log_store) in sample_lakehouse_logs(
                    now,
                    gold.key.clone(),
                    silver.key.clone(),
                    bronze.key.clone(),
                ) {
                    if let Ok(h) = sqlly_fabric::table_health::read_lakehouse(
                        &log_store,
                        key,
                        &LogLimits::default(),
                        4,
                        now,
                        FactSource::SampleData,
                        |_, _| {},
                    )
                    .await
                    {
                        table_health.extend(h.tables);
                    }
                }
            }
            let report = analyze_hotspots(HotspotInput {
                inventory: &sample.inventory,
                capacities: &[],
                runs: &store.runs,
                schedules: &schedules,
                table_health: &table_health,
                now,
            });
            match args.format {
                OutputFormat::Csv => Ok(hotspots_to_csv(&report)),
                OutputFormat::Markdown => Ok(hotspots_to_markdown(&report)),
                OutputFormat::Json | OutputFormat::Mermaid => {
                    hotspots_to_json(&report).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::DeltaHistory {
            workspace,
            lakehouse,
            table,
            max_commits,
        } => {
            let table_dir = if table.starts_with("Tables/") {
                table.clone()
            } else {
                format!("Tables/{table}")
            };
            let report = if args.sample {
                let sample = sample_tenant(now);
                let lhs: Vec<&Item> = sample
                    .inventory
                    .items
                    .iter()
                    .filter(|i| matches!(i.item_type, ItemType::Lakehouse))
                    .collect();
                let gold = lhs
                    .first()
                    .ok_or_else(|| "no lakehouse in sample tenant".to_string())?;
                let silver = lhs.get(1).copied().unwrap_or(gold);
                let bronze = lhs.get(2).copied().unwrap_or(gold);
                let logs = sample_lakehouse_logs(
                    now,
                    gold.key.clone(),
                    silver.key.clone(),
                    bronze.key.clone(),
                );
                let (_, store) = &logs[0];
                read_delta_history(store, &table_dir, max_commits)
                    .await
                    .map_err(|e| e.to_string())?
            } else {
                let ws =
                    workspace.ok_or_else(|| "--workspace is required in live mode".to_string())?;
                let lh =
                    lakehouse.ok_or_else(|| "--lakehouse is required in live mode".to_string())?;
                let bearer =
                    require_token(&args.onelake_token, "--onelake-token", "ONELAKE_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let key = ResourceKey {
                    workspace_id: ws,
                    item_id: lh,
                };
                let client = OneLakeClient::new(&transport, &bearer, key);
                read_delta_history(&client, &table_dir, max_commits)
                    .await
                    .map_err(|e| e.to_string())?
            };
            match args.format {
                OutputFormat::Csv => Ok(delta_history_to_csv(&report)),
                OutputFormat::Markdown => Ok(delta_history_to_markdown(&report)),
                OutputFormat::Json | OutputFormat::Mermaid => {
                    delta_history_to_json(&report).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::FilePreview {
            workspace,
            item,
            path,
            max_rows,
        } => {
            let bearer = require_token(&args.onelake_token, "--onelake-token", "ONELAKE_TOKEN")?;
            let transport = ReqwestTransport::new()?;
            let key = ResourceKey {
                workspace_id: workspace,
                item_id: item,
            };
            let client = OneLakeClient::new(&transport, &bearer, key);
            let preview = preview_onelake_file(&client, &path, 8 * 1024 * 1024, max_rows)
                .await
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&preview).map_err(|e| e.to_string())
        }

        FabricSubcommand::Preflight { from, to, fail_on } => {
            if !args.sample {
                return Err(
                    "CLI preflight currently requires --sample (or run from Fabric Studio Environments for live workspaces)"
                        .into(),
                );
            }
            let sample = sample_tenant(now);
            let decoded: Vec<(ResourceKey, DecodedDefinition)> = sample
                .definitions
                .iter()
                .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
                .collect();
            let def_refs: Vec<(ResourceKey, &DecodedDefinition)> =
                decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
            let stages = BTreeMap::new();
            let envs = workspace_envs(&sample.inventory.workspaces, &stages);
            let env_index =
                EnvIndex::new(&sample.inventory.items, &sample.inventory.workspaces, &envs);
            let findings = env_index.scan_definitions(&def_refs);
            let summary = sample
                .deployment
                .inventory
                .pipelines
                .first()
                .ok_or_else(|| "no deployment pipeline in sample tenant".to_string())?;
            let stage_list = summary
                .stages
                .as_ref()
                .map_err(|e| format!("sample stages unavailable: {e}"))?;
            let from_stage = stage_list
                .iter()
                .find(|s| {
                    s.display_name
                        .to_ascii_lowercase()
                        .contains(&from.to_ascii_lowercase())
                })
                .or_else(|| stage_list.first())
                .ok_or_else(|| "no source stage found".to_string())?;
            let to_stage = stage_list
                .iter()
                .find(|s| {
                    s.display_name
                        .to_ascii_lowercase()
                        .contains(&to.to_ascii_lowercase())
                })
                .or_else(|| stage_list.last())
                .ok_or_else(|| "no target stage found".to_string())?;
            let report = run_preflight(PreflightInput {
                inventory: &sample.inventory,
                pipeline: &summary.pipeline,
                from_stage,
                to_stage,
                comparison: None,
                cross_env_findings: &findings,
                source_git_status: None,
                target_git_status: None,
                target_drift_reports: &[],
                shortcuts: &[],
            });
            let out = match args.format {
                OutputFormat::Csv => preflight_to_csv(&report),
                OutputFormat::Markdown => preflight_to_markdown(&report),
                OutputFormat::Json | OutputFormat::Mermaid => {
                    preflight_to_json(&report).map_err(|e| e.to_string())?
                }
            };
            let fail_on_warn = fail_on.eq_ignore_ascii_case("warn");
            if report.exit_code(fail_on_warn) != 0 {
                println!("{out}");
                return Err(format!(
                    "preflight gate failed ({} fail, {} warn)",
                    report.fail_count, report.warn_count
                ));
            }
            Ok(out)
        }

        FabricSubcommand::DirectLake { sku } => {
            if !args.sample {
                return Err(
                    "CLI direct-lake audit currently requires --sample (or use Fabric Studio UI for live lakehouse logs)"
                        .into(),
                );
            }
            let sample = sample_tenant(now);
            let decoded: Vec<(ResourceKey, DecodedDefinition)> = sample
                .definitions
                .iter()
                .map(|(k, raw)| (k.clone(), decode_definition(raw, MAX_PART_BYTES)))
                .collect();
            let lhs: Vec<&Item> = sample
                .inventory
                .items
                .iter()
                .filter(|i| matches!(i.item_type, ItemType::Lakehouse))
                .collect();
            let mut table_health = Vec::new();
            if let Some(gold) = lhs.first() {
                let silver = lhs.get(1).copied().unwrap_or(gold);
                let bronze = lhs.get(2).copied().unwrap_or(gold);
                for (key, log_store) in sample_lakehouse_logs(
                    now,
                    gold.key.clone(),
                    silver.key.clone(),
                    bronze.key.clone(),
                ) {
                    if let Ok(h) = sqlly_fabric::table_health::read_lakehouse(
                        &log_store,
                        key,
                        &LogLimits::default(),
                        4,
                        now,
                        FactSource::SampleData,
                        |_, _| {},
                    )
                    .await
                    {
                        table_health.extend(h.tables);
                    }
                }
            }
            let capacities: Vec<Capacity> = sample
                .inventory
                .workspaces
                .iter()
                .filter_map(|w| w.capacity_id.as_ref())
                .map(|cid| Capacity {
                    id: cid.clone(),
                    display_name: format!("Sample {sku}"),
                    sku: sku.clone(),
                    region: "eastus".into(),
                    state: "Active".into(),
                })
                .collect();
            let report = audit_direct_lake(&sample.inventory, &decoded, &capacities, &table_health);
            match args.format {
                OutputFormat::Csv => Ok(direct_lake_to_csv(&report)),
                OutputFormat::Markdown => Ok(direct_lake_to_markdown(&report)),
                OutputFormat::Json | OutputFormat::Mermaid => {
                    direct_lake_to_json(&report).map_err(|e| e.to_string())
                }
            }
        }
    }
}
