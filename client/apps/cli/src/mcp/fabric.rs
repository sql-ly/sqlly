//! Strictly read-only Microsoft Fabric MCP tool handlers (`fabric_*`).
//!
//! Exposes inventory, cross-definition search, lineage, hotspot analysis,
//! pre-promotion preflight checks, Delta table health, Direct Lake guardrails,
//! Delta commit history, T-SQL compatibility linting, local Semantic Model BPA,
//! column-level impact analysis, effective access simulation, Delta maintenance
//! planning, and schedule staggering to AI agents.

pub mod agents;
pub mod capacity;
pub mod devops;
pub mod discover;
pub mod governance;
pub mod models;
pub mod monitor;
pub mod onelake_ops;
pub mod schema;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlly_fabric::bpa::{bpa_to_json, sample_bpa_report};
use sqlly_fabric::capacity_metrics::{CapacityMetricsInput, analyze_capacity_metrics};
use sqlly_fabric::cross_env::{EnvIndex, workspace_envs};
use sqlly_fabric::definition::{DecodedDefinition, decode_definition};
use sqlly_fabric::delta_log::{LogLimits, discover_tables};
use sqlly_fabric::deployment::{compare_stages, stage_assignments};
use sqlly_fabric::direct_lake::{audit_direct_lake, direct_lake_to_json};
use sqlly_fabric::effective_access::{
    effective_access_to_json, sample_effective_access_input, simulate_effective_access,
};
use sqlly_fabric::export::{ExportFormat, export_inventory};
use sqlly_fabric::freshness_sla::evaluate_freshness_and_fallbacks;
use sqlly_fabric::hotspots::{HotspotInput, analyze_hotspots, hotspots_to_json};
use sqlly_fabric::lineage::{Direction, LineageGraph};
use sqlly_fabric::maintenance_planner::{
    DEFAULT_RETENTION_HOURS, build_maintenance_plan, from_table_health, maintenance_plan_to_json,
};
use sqlly_fabric::onelake_files::analyze_onelake_files;
use sqlly_fabric::preflight::{PreflightInput, preflight_to_json, run_preflight};
use sqlly_fabric::rest::{FabricClient, FabricTransport, HttpReply, HttpRequest, Method, Sleeper};
use sqlly_fabric::sample::{
    sample_lakehouse_stores, sample_run_history, sample_schedules, sample_tenant,
};
use sqlly_fabric::schedule_optimizer::{sample_stagger_plan, stagger_plan_to_json};
use sqlly_fabric::schema_evolution::{sample_schema_evolution, schema_evolution_to_json};
use sqlly_fabric::search::{SearchQuery, search_definitions, search_to_json};
use sqlly_fabric::surface_export::{lineage_to_json, lineage_to_mermaid, table_health_to_json};
use sqlly_fabric::table_health::{LakehouseHealth, TableHealth, read_lakehouse};
use sqlly_fabric::tenant_governance::{TenantGovernanceInput, audit_tenant_governance};
use sqlly_fabric::time_travel::{delta_history_to_json, diff_commit_schemas, read_delta_history};
use sqlly_fabric::workspace_meta::Capacity;
use sqlly_fabric::{FactSource, Inventory, ResourceKey};
use sqlly_intel::fabric_tsql::{FabricSqlMode, FabricTsqlSeverity, lint_fabric_tsql};

use crate::fabric_cmd::{
    FreshnessSlaInput, OneLakeFilesInput, parse_capacity_sku, sample_capacity_metrics_input,
    sample_freshness_sla_input, sample_onelake_files_input, sample_tenant_governance_input,
};

use crate::fabric_columns;
use sqlly_fabric::column_lineage::load::Material;
use std::path::{Path, PathBuf};

use super::tools::{
    FabricBpaRequest, FabricCapacityMetricsRequest, FabricColumnImpactRequest,
    FabricDeltaHistoryRequest, FabricDirectLakeRequest, FabricEffectiveAccessRequest,
    FabricFreshnessSlaRequest, FabricHotspotsRequest, FabricInventoryRequest, FabricLineageRequest,
    FabricMaintenancePlanRequest, FabricOneLakeFilesRequest, FabricPreflightRequest,
    FabricScheduleOptimizeRequest, FabricSearchRequest, FabricTableHealthRequest,
    FabricTenantAuditRequest, FabricTsqlLintRequest,
};

const MAX_PART_BYTES: usize = 8 * 1024 * 1024;
/// Most definitions one column question downloads.
const MAX_COLUMN_ITEMS: usize = 500;
const SAMPLE_CAPACITY_ID: &str = "0d6a3f81-7c2e-4b59-9a14-e3f8b2c6d047";

struct ReqwestFabricTransport {
    client: reqwest::Client,
}

impl ReqwestFabricTransport {
    fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent("sqlly-cli-mcp")
            // Fabric marks its empty 202 answers as gzip; unpacking nothing
            // fails, and an accepted change would read as a lost answer.
            .no_gzip()
            // A redirected request could reach another host or look like a
            // success it was not.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
            .build()
            .map_err(|e| format!("failed to build HTTP client: {e}"))?;
        Ok(Self { client })
    }
}

#[async_trait::async_trait(?Send)]
impl FabricTransport for ReqwestFabricTransport {
    async fn send(&self, req: &HttpRequest, bearer: &str) -> Result<HttpReply, String> {
        let method = match req.method {
            Method::Get => reqwest::Method::GET,
            Method::Post => reqwest::Method::POST,
            Method::Put => reqwest::Method::PUT,
            Method::Patch => reqwest::Method::PATCH,
            Method::Delete => reqwest::Method::DELETE,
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
        } else if req.method != Method::Get {
            // Over HTTP/1.1 Fabric refuses a change without a length (411).
            builder = builder.header("Content-Length", "0");
        }
        let resp = builder
            .send()
            .await
            .map_err(|e| format!("Fabric HTTP request failed: {e}"))?;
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
            .map_err(|e| format!("failed reading Fabric HTTP response body: {e}"))?;
        Ok(HttpReply {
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

fn fabric_token() -> Option<String> {
    std::env::var("FABRIC_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn missing_credentials_message(tool_name: &str, needs_onelake: bool) -> String {
    if needs_onelake {
        format!(
            "{tool_name}: live Fabric mode requires `FABRIC_TOKEN` (and `ONELAKE_TOKEN` for OneLake Delta log reads). Pass `sample: true` to inspect the built-in Larkspur sample tenant, or set `FABRIC_TOKEN` / `ONELAKE_TOKEN` in the MCP server environment."
        )
    } else {
        format!(
            "{tool_name}: `FABRIC_TOKEN` is not set. Pass `sample: true` to inspect the built-in Larkspur sample tenant, or set `FABRIC_TOKEN` in the MCP server environment for live read-only Fabric REST access."
        )
    }
}

fn live_unsupported_message(tool_name: &str, reason: &str) -> String {
    format!(
        "{tool_name}: {reason}. Pass `sample: true` to run against the built-in Larkspur sample tenant, or use `sqlly-cli fabric` with the required live workspace/lakehouse arguments."
    )
}

fn sample_capacities() -> Vec<Capacity> {
    vec![Capacity {
        id: SAMPLE_CAPACITY_ID.to_string(),
        display_name: "Larkspur F64".to_string(),
        sku: "F64".to_string(),
        region: "West US 2".to_string(),
        state: "Active".to_string(),
    }]
}

fn filter_inventory_by_workspace(inv: &Inventory, workspace: &str) -> Inventory {
    let needle = workspace.trim().to_ascii_lowercase();
    let workspaces: Vec<_> = inv
        .workspaces
        .iter()
        .filter(|w| {
            w.id.eq_ignore_ascii_case(&needle)
                || w.display_name.to_ascii_lowercase().contains(&needle)
        })
        .cloned()
        .collect();
    let ws_ids: BTreeSet<&str> = workspaces.iter().map(|w| w.id.as_str()).collect();
    let items = inv
        .items
        .iter()
        .filter(|i| ws_ids.contains(i.key.workspace_id.as_str()))
        .cloned()
        .collect();
    let failed_workspaces = inv
        .failed_workspaces
        .iter()
        .filter(|f| {
            f.id.eq_ignore_ascii_case(&needle) || f.name.to_ascii_lowercase().contains(&needle)
        })
        .cloned()
        .collect();
    Inventory {
        workspaces,
        items,
        failed_workspaces,
        complete: inv.complete,
        observed_at: inv.observed_at,
        source: inv.source,
    }
}

fn decode_sample_definitions(
    raw: &[(ResourceKey, sqlly_fabric::definition::RawDefinition)],
) -> Vec<(ResourceKey, DecodedDefinition)> {
    raw.iter()
        .map(|(k, r)| (k.clone(), decode_definition(r, MAX_PART_BYTES)))
        .collect()
}

fn read_sample_lakehouse_health(now: DateTime<Utc>) -> Vec<(ResourceKey, LakehouseHealth)> {
    let stores = sample_lakehouse_stores(now);
    let mut out = Vec::new();
    for (key, store) in stores {
        let res = futures::executor::block_on(read_lakehouse(
            &store,
            key.clone(),
            &LogLimits::default(),
            4,
            now,
            FactSource::SampleData,
            |_, _| {},
        ));
        if let Ok(lh) = res {
            out.push((key, lh));
        }
    }
    out
}

async fn run_live_fabric<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce(String) -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    let token = fabric_token().ok_or_else(|| "FABRIC_TOKEN is not set".to_string())?;
    tokio::task::spawn_blocking(move || f(token))
        .await
        .map_err(|e| format!("Fabric background task failed: {e}"))?
}

fn block_on_live<Fut, T>(fut: Fut) -> Result<T, String>
where
    Fut: std::future::Future<Output = Result<T, String>>,
{
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build Fabric runtime: {e}"))?;
    rt.block_on(fut)
}

// 1. fabric_inventory
pub async fn handle_inventory(req: FabricInventoryRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let tenant = sample_tenant(Utc::now());
        let inv = match req.workspace.as_deref().filter(|w| !w.trim().is_empty()) {
            Some(ws) => filter_inventory_by_workspace(&tenant.inventory, ws),
            None => tenant.inventory,
        };
        return Ok(export_inventory(&inv, ExportFormat::Json));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_inventory", false));
    }

    let ws_filter = req.workspace;
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let inv = client
                .load_inventory(Utc::now())
                .await
                .map_err(|e| format!("fabric_inventory failed: {e}"))?;
            let filtered = match ws_filter.as_deref().filter(|w| !w.trim().is_empty()) {
                Some(ws) => filter_inventory_by_workspace(&inv, ws),
                None => inv,
            };
            Ok(export_inventory(&filtered, ExportFormat::Json))
        })
    })
    .await
}

// 2. fabric_search
pub async fn handle_search(req: FabricSearchRequest) -> Result<String, String> {
    let mut query = SearchQuery::literal(req.pattern);
    query.regex = req.regex.unwrap_or(false);
    query.case_sensitive = req.case_sensitive.unwrap_or(false);

    if req.sample == Some(true) {
        let tenant = sample_tenant(Utc::now());
        let decoded = decode_sample_definitions(&tenant.definitions);
        let report = search_definitions(&tenant.inventory, &decoded, &query)?;
        return search_to_json(&report)
            .map_err(|e| format!("failed to serialize search report: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_search", false));
    }

    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let inv = client
                .load_inventory(Utc::now())
                .await
                .map_err(|e| format!("fabric_search inventory failed: {e}"))?;
            let keys: Vec<ResourceKey> = inv.items.iter().map(|i| i.key.clone()).collect();
            let fetched = client.get_definitions(&keys, 4, |_, _| {}).await;
            let decoded: Vec<(ResourceKey, DecodedDefinition)> = fetched
                .into_iter()
                .filter_map(|(k, res)| {
                    res.ok()
                        .map(|raw| (k, decode_definition(&raw, MAX_PART_BYTES)))
                })
                .collect();
            let report = search_definitions(&inv, &decoded, &query)?;
            search_to_json(&report).map_err(|e| format!("failed to serialize search report: {e}"))
        })
    })
    .await
}

fn format_lineage_output(
    graph: &LineageGraph,
    inv: &Inventory,
    item_id: Option<&str>,
    format: Option<&str>,
) -> Result<String, String> {
    let fmt = format.unwrap_or("json").trim().to_ascii_lowercase();
    if fmt != "json" && fmt != "mermaid" {
        return Err(format!(
            "fabric_lineage: unsupported format `{fmt}`. Use `\"json\"` or `\"mermaid\"`."
        ));
    }

    let focused_graph = if let Some(raw_id) = item_id.map(str::trim).filter(|s| !s.is_empty()) {
        let matched = inv.items.iter().find(|i| {
            i.key.item_id.eq_ignore_ascii_case(raw_id)
                || i.display_name.eq_ignore_ascii_case(raw_id)
        });
        let Some(item) = matched else {
            return Err(format!(
                "fabric_lineage: item `{raw_id}` not found in inventory."
            ));
        };
        let upstream = graph.walk(&item.key, Direction::Upstream, 10);
        let downstream = graph.walk(&item.key, Direction::Downstream, 10);
        let mut sub = LineageGraph::new();
        sub.mark_inspected(item.key.clone());
        for row in upstream.into_iter().chain(downstream) {
            sub.mark_inspected(row.key);
            sub.add_edge(row.edge);
        }
        Some((item.key.clone(), sub))
    } else {
        None
    };

    let target_graph = focused_graph.as_ref().map(|(_, g)| g).unwrap_or(graph);

    if fmt == "mermaid" {
        Ok(lineage_to_mermaid(target_graph, inv))
    } else if let Some((focus_key, sub)) = focused_graph {
        let base_str = lineage_to_json(&sub, inv);
        let mut base: Value =
            serde_json::from_str(&base_str).unwrap_or_else(|_| json!({ "edges": [] }));
        if let Some(obj) = base.as_object_mut() {
            obj.insert("focusItemId".to_string(), json!(focus_key.item_id));
            obj.insert(
                "focusWorkspaceId".to_string(),
                json!(focus_key.workspace_id),
            );
        }
        serde_json::to_string_pretty(&base)
            .map_err(|e| format!("failed to serialize lineage JSON: {e}"))
    } else {
        Ok(lineage_to_json(target_graph, inv))
    }
}

// 3. fabric_lineage
pub async fn handle_lineage(req: FabricLineageRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let decoded = decode_sample_definitions(&tenant.definitions);
        let refs: Vec<(ResourceKey, &DecodedDefinition)> =
            decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let mut graph = LineageGraph::new();
        graph.add_edges(tenant.declared_edges);
        graph.declare_from_definitions(&tenant.inventory.items, &refs, now);
        graph.infer_from_definitions(&tenant.inventory.items, &refs, now);
        return format_lineage_output(
            &graph,
            &tenant.inventory,
            req.item_id.as_deref(),
            req.format.as_deref(),
        );
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_lineage", false));
    }

    let item_id = req.item_id;
    let format = req.format;
    run_live_fabric(move |token| {
        block_on_live(async move {
            let now = Utc::now();
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let inv = client
                .load_inventory(now)
                .await
                .map_err(|e| format!("fabric_lineage inventory failed: {e}"))?;
            let keys: Vec<ResourceKey> = inv.items.iter().map(|i| i.key.clone()).collect();
            let fetched = client.get_definitions(&keys, 4, |_, _| {}).await;
            let decoded: Vec<(ResourceKey, DecodedDefinition)> = fetched
                .into_iter()
                .filter_map(|(k, res)| {
                    res.ok()
                        .map(|raw| (k, decode_definition(&raw, MAX_PART_BYTES)))
                })
                .collect();
            let refs: Vec<(ResourceKey, &DecodedDefinition)> =
                decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
            let mut graph = LineageGraph::new();
            graph.declare_from_definitions(&inv.items, &refs, now);
            graph.infer_from_definitions(&inv.items, &refs, now);
            format_lineage_output(&graph, &inv, item_id.as_deref(), format.as_deref())
        })
    })
    .await
}

// 4. fabric_hotspots
pub async fn handle_hotspots(req: FabricHotspotsRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let capacities = sample_capacities();
        let schedules = sample_schedules(now);
        let run_history = sample_run_history(now);
        let table_health: Vec<TableHealth> = read_sample_lakehouse_health(now)
            .into_iter()
            .flat_map(|(_, lh)| lh.tables)
            .collect();
        let report = analyze_hotspots(HotspotInput {
            inventory: &tenant.inventory,
            capacities: &capacities,
            runs: &run_history.runs,
            schedules: &schedules,
            table_health: &table_health,
            now,
        });
        return hotspots_to_json(&report)
            .map_err(|e| format!("failed to serialize hotspot report: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_hotspots", false));
    }

    Err(live_unsupported_message(
        "fabric_hotspots",
        "live capacity hotspot triage aggregates capacities, schedules, run history, and OneLake Delta health",
    ))
}

// 5. fabric_preflight
pub async fn handle_preflight(req: FabricPreflightRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let summary = tenant
            .deployment
            .inventory
            .pipelines
            .first()
            .ok_or_else(|| "sample tenant has no deployment pipeline".to_string())?;
        let stages = summary
            .stages
            .as_ref()
            .map_err(|e| format!("sample stages unavailable: {e}"))?;
        if stages.len() < 2 {
            return Err("deployment pipeline requires at least two stages".to_string());
        }

        let find_stage = |name: Option<&str>, default_ix: usize| -> Result<usize, String> {
            match name.map(str::trim).filter(|s| !s.is_empty()) {
                Some(n) => stages
                    .iter()
                    .position(|s| {
                        s.display_name.eq_ignore_ascii_case(n)
                            || s.display_name
                                .to_ascii_lowercase()
                                .starts_with(&n.to_ascii_lowercase())
                    })
                    .ok_or_else(|| {
                        let available: Vec<&str> =
                            stages.iter().map(|s| s.display_name.as_str()).collect();
                        format!(
                            "fabric_preflight: unknown stage `{n}`. Available stages: {}",
                            available.join(", ")
                        )
                    }),
                None => Ok(default_ix),
            }
        };

        let from_ix = find_stage(req.from_stage.as_deref(), 0)?;
        let default_to = (from_ix + 1).min(stages.len() - 1);
        let to_ix = find_stage(req.to_stage.as_deref(), default_to)?;

        let decoded = decode_sample_definitions(&tenant.definitions);
        let def_refs: Vec<(ResourceKey, &DecodedDefinition)> =
            decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let assignments = stage_assignments(&tenant.deployment.inventory);
        let envs = workspace_envs(&tenant.inventory.workspaces, &assignments);
        let index = EnvIndex::new(&tenant.inventory.items, &tenant.inventory.workspaces, &envs);
        let cross_env_findings = index.scan_definitions(&def_refs);

        let comparison = tenant.deployment.details.first().map(|detail| {
            let stage_slices: Vec<&[sqlly_fabric::deployment::StageItem]> = detail
                .stage_items
                .iter()
                .map(|si| si.items.as_ref().map(|l| l.items.as_slice()).unwrap_or(&[]))
                .collect();
            compare_stages(&stage_slices, from_ix, to_ix, None, 200)
        });

        let report = run_preflight(PreflightInput {
            inventory: &tenant.inventory,
            pipeline: &summary.pipeline,
            from_stage: &stages[from_ix],
            to_stage: &stages[to_ix],
            comparison: comparison.as_ref(),
            cross_env_findings: &cross_env_findings,
            source_git_status: None,
            target_git_status: None,
            target_drift_reports: &[],
            shortcuts: &[],
        });

        return preflight_to_json(&report)
            .map_err(|e| format!("failed to serialize preflight report: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_preflight", false));
    }

    Err(live_unsupported_message(
        "fabric_preflight",
        "live deployment preflight requires a deployment pipeline ID and stage workspace bindings",
    ))
}

// 6. fabric_table_health
pub async fn handle_table_health(req: FabricTableHealthRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let healths = read_sample_lakehouse_health(now);
        let mut lakehouses = Vec::with_capacity(healths.len());
        for (key, lh) in &healths {
            let name = tenant
                .inventory
                .item(key)
                .map(|i| i.display_name.as_str())
                .unwrap_or(&key.item_id);
            let raw = table_health_to_json(lh, name);
            let parsed: Value = serde_json::from_str(&raw)
                .map_err(|e| format!("failed to parse lakehouse health JSON: {e}"))?;
            lakehouses.push(parsed);
        }
        return serde_json::to_string_pretty(&json!({
            "source": "sample",
            "lakehouses": lakehouses,
        }))
        .map_err(|e| format!("failed to serialize table health JSON: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_table_health", true));
    }

    Err(live_unsupported_message(
        "fabric_table_health",
        "live Delta table health requires `ONELAKE_TOKEN`, workspace ID, and lakehouse ID",
    ))
}

// 7. fabric_direct_lake
pub async fn handle_direct_lake(req: FabricDirectLakeRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let decoded = decode_sample_definitions(&tenant.definitions);
        let capacities = sample_capacities();
        let table_health: Vec<TableHealth> = read_sample_lakehouse_health(now)
            .into_iter()
            .flat_map(|(_, lh)| lh.tables)
            .collect();
        let report = audit_direct_lake(&tenant.inventory, &decoded, &capacities, &table_health);
        return direct_lake_to_json(&report)
            .map_err(|e| format!("failed to serialize Direct Lake report: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_direct_lake", true));
    }

    Err(live_unsupported_message(
        "fabric_direct_lake",
        "live Direct Lake guardrail auditing requires Semantic Model definitions, capacity SKU, and OneLake Delta table health",
    ))
}

// 8. fabric_delta_history
pub async fn handle_delta_history(req: FabricDeltaHistoryRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let stores = sample_lakehouse_stores(now);
        let requested = req
            .table
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        for (_, store) in &stores {
            let discovery = futures::executor::block_on(discover_tables(store));
            let Ok(disc) = discovery else {
                continue;
            };
            let matched = disc.tables.iter().find(|tp| match requested {
                Some(needle) => {
                    let clean = needle.trim_start_matches("Tables/").trim_matches('/');
                    tp.name.eq_ignore_ascii_case(clean)
                        || tp.display().eq_ignore_ascii_case(clean)
                        || tp.dir().eq_ignore_ascii_case(needle)
                }
                None => true,
            });
            if let Some(tp) = matched {
                let history = futures::executor::block_on(read_delta_history(store, &tp.dir(), 50))
                    .map_err(|e| format!("fabric_delta_history read failed: {e}"))?;
                let mut diffs = Vec::new();
                let mut versions: Vec<u64> = history.commits.iter().map(|c| c.version).collect();
                versions.sort_unstable();
                for pair in versions.windows(2) {
                    if let Some(diff) = diff_commit_schemas(&history, pair[0], pair[1])
                        && (!diff.added.is_empty()
                            || !diff.removed.is_empty()
                            || !diff.type_changed.is_empty())
                    {
                        diffs.push(diff);
                    }
                }
                let history_json: Value = serde_json::from_str(
                    &delta_history_to_json(&history)
                        .map_err(|e| format!("failed to serialize delta history: {e}"))?,
                )
                .map_err(|e| format!("failed to parse delta history JSON: {e}"))?;
                let evolution_json: Value = serde_json::from_str(
                    &schema_evolution_to_json(&sample_schema_evolution())
                        .map_err(|e| format!("failed to serialize schema evolution: {e}"))?,
                )
                .map_err(|e| format!("failed to parse schema evolution JSON: {e}"))?;
                return serde_json::to_string_pretty(&json!({
                    "history": history_json,
                    "schemaDiffs": diffs,
                    "sampleSchemaEvolution": evolution_json,
                }))
                .map_err(|e| format!("failed to serialize delta history output: {e}"));
            }
        }

        return Err(format!(
            "fabric_delta_history: table `{}` not found in sample lakehouses.",
            requested.unwrap_or("(default)")
        ));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_delta_history", true));
    }

    Err(live_unsupported_message(
        "fabric_delta_history",
        "live Delta history reads require `ONELAKE_TOKEN`, workspace ID, lakehouse ID, and table path",
    ))
}

// 9. fabric_tsql_lint
pub async fn handle_tsql_lint(req: FabricTsqlLintRequest) -> Result<String, String> {
    let (mode, mode_label) = match req
        .mode
        .as_deref()
        .map(|m| m.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("") | Some("warehouse") => (FabricSqlMode::Warehouse, "warehouse"),
        Some("sql-endpoint")
        | Some("sql_endpoint")
        | Some("endpoint")
        | Some("sql-analytics-endpoint") => (FabricSqlMode::SqlAnalyticsEndpoint, "sql-endpoint"),
        Some("snapshot") => (FabricSqlMode::WarehouseSnapshot, "snapshot"),
        Some("sql-database" | "sql_database") => (FabricSqlMode::SqlDatabase, "sql-database"),
        Some(other) => {
            return Err(format!(
                "fabric_tsql_lint: unknown mode `{other}`. Use `\"warehouse\"`, `\"sql-endpoint\"`, `\"snapshot\"` or `\"sql-database\"`."
            ));
        }
    };

    let diagnostics = lint_fabric_tsql(&req.sql, mode);
    let error_count = diagnostics
        .iter()
        .filter(|d| d.severity == FabricTsqlSeverity::Error)
        .count();
    let warning_count = diagnostics
        .iter()
        .filter(|d| d.severity == FabricTsqlSeverity::Warning)
        .count();

    let items: Vec<Value> = diagnostics
        .iter()
        .map(|d| {
            json!({
                "code": d.code,
                "severity": match d.severity {
                    FabricTsqlSeverity::Error => "error",
                    FabricTsqlSeverity::Warning => "warning",
                },
                "message": d.message,
                "suggestion": d.suggestion,
                "line": d.line,
                "column": d.column,
                "start": d.start,
                "end": d.end,
            })
        })
        .collect();

    serde_json::to_string_pretty(&json!({
        "mode": mode_label,
        "diagnosticCount": items.len(),
        "errorCount": error_count,
        "warningCount": warning_count,
        "diagnostics": items,
    }))
    .map_err(|e| format!("failed to serialize T-SQL lint diagnostics: {e}"))
}

// 10. fabric_bpa
pub async fn handle_bpa(req: FabricBpaRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let report = sample_bpa_report();
        return bpa_to_json(&report).map_err(|e| format!("failed to serialize BPA report: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_bpa", false));
    }

    Err(live_unsupported_message(
        "fabric_bpa",
        "live Semantic Model BPA requires a workspace ID and Semantic Model item ID to fetch TMDL parts",
    ))
}

// 11. fabric_column_impact
/// A folder inside the project folder this MCP client works in. Anything
/// else on the computer is refused.
fn folder_in(root: Option<&Path>, asked: &str) -> Result<PathBuf, String> {
    let root = root.ok_or(
        "fabric_column_impact: `repo` needs a project folder. Start the server with `--workspace <folder>` or use a client that shares its roots.",
    )?;
    let root = root
        .canonicalize()
        .map_err(|e| format!("fabric_column_impact: the project folder cannot be read: {e}"))?;
    root.join(asked.trim())
        .canonicalize()
        .ok()
        .filter(|p| p.starts_with(&root))
        .ok_or_else(|| {
            "fabric_column_impact: `repo` must be a folder inside the project folder.".to_string()
        })
}

/// Raises its flag when the call it belongs to is over.
#[derive(Default)]
struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub async fn handle_column_impact(
    req: FabricColumnImpactRequest,
    root: Option<PathBuf>,
) -> Result<String, String> {
    if req.table.trim().is_empty() || req.column.trim().is_empty() {
        return Err("fabric_column_impact: both `table` and `column` must be non-empty.".into());
    }
    let upstream = match req.direction.as_deref().unwrap_or("impact") {
        "impact" => false,
        "sources" => true,
        other => {
            return Err(format!(
                "fabric_column_impact: unknown direction `{other}`; use `impact` or `sources`."
            ));
        }
    };
    let markdown = match req.format.as_deref().unwrap_or("json") {
        "json" => false,
        "markdown" => true,
        other => {
            return Err(format!(
                "fabric_column_impact: unknown format `{other}`; use `json` or `markdown`."
            ));
        }
    };
    // A client that gives up drops this call; the reading then stops too.
    let stop = StopOnDrop::default();
    let stopped = stop.0.clone();
    let answer = move |material: Material| -> Result<String, String> {
        let graph = fabric_columns::graph(&material, &|| stopped.load(Ordering::Relaxed))?;
        let answer = fabric_columns::ask(&graph, &req.table, &[req.column], upstream)?;
        Ok(if markdown {
            answer.markdown()
        } else {
            answer.json()
        })
    };

    if req.sample == Some(true) {
        return answer(fabric_columns::from_sample());
    }
    if let Some(asked) = req.repo.as_deref().filter(|r| !r.trim().is_empty()) {
        let dir = folder_in(root.as_deref(), asked)?;
        return tokio::task::spawn_blocking(move || answer(fabric_columns::from_repo(&dir)?))
            .await
            .map_err(|e| format!("reading the folder failed: {e}"))?;
    }
    if fabric_token().is_none() {
        return Err(format!(
            "{} Or pass `repo` to read a Git folder.",
            missing_credentials_message("fabric_column_impact", false)
        ));
    }
    let workspace = req.workspace;
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            answer(
                fabric_columns::from_service(
                    &client,
                    workspace.as_deref(),
                    MAX_COLUMN_ITEMS,
                    |_, _| {},
                )
                .await?,
            )
        })
    })
    .await
}

// 12. fabric_effective_access
pub async fn handle_effective_access(req: FabricEffectiveAccessRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let input = sample_effective_access_input();
        let filter = req
            .principal
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let matrix = simulate_effective_access(&input, filter);
        return effective_access_to_json(&matrix)
            .map_err(|e| format!("failed to serialize effective access matrix: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message(
            "fabric_effective_access",
            false,
        ));
    }

    Err(live_unsupported_message(
        "fabric_effective_access",
        "live effective access simulation combines workspace roles, admin shares, SQL GRANT/DENY, and OneLake Data Access Roles",
    ))
}

// 13. fabric_maintenance_plan
pub async fn handle_maintenance_plan(req: FabricMaintenancePlanRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let now = Utc::now();
        let tenant = sample_tenant(now);
        let retention = req.retention_hours.unwrap_or(DEFAULT_RETENTION_HOURS);
        let healths = read_sample_lakehouse_health(now);
        let mut inputs = Vec::new();
        for (key, lh) in &healths {
            let ws_name = tenant
                .inventory
                .workspace(&key.workspace_id)
                .map(|w| w.display_name.as_str())
                .unwrap_or("Sample Workspace");
            let lh_name = tenant
                .inventory
                .item(key)
                .map(|i| i.display_name.as_str())
                .unwrap_or(&key.item_id);
            for t in &lh.tables {
                let orphan_bytes = match t.table.name.as_str() {
                    "orders" => 18 * 1024 * 1024 * 1024,
                    "customers" => 6 * 1024 * 1024 * 1024,
                    "raw_orders" => 35 * 1024 * 1024 * 1024,
                    _ => 0,
                };
                if t.log.is_ok() && t.files().is_some() {
                    inputs.push(from_table_health(ws_name, lh_name, t, orphan_bytes));
                }
            }
        }
        let plan = build_maintenance_plan(&inputs, retention);
        return maintenance_plan_to_json(&plan)
            .map_err(|e| format!("failed to serialize maintenance plan: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_maintenance_plan", true));
    }

    Err(live_unsupported_message(
        "fabric_maintenance_plan",
        "live Delta maintenance planning requires `ONELAKE_TOKEN` and target lakehouse Delta logs",
    ))
}

// 14. fabric_schedule_optimize
pub async fn handle_schedule_optimize(
    req: FabricScheduleOptimizeRequest,
) -> Result<String, String> {
    if req.sample == Some(true) {
        let plan = sample_stagger_plan();
        return stagger_plan_to_json(&plan)
            .map_err(|e| format!("failed to serialize schedule stagger plan: {e}"));
    }

    if fabric_token().is_none() {
        return Err(missing_credentials_message(
            "fabric_schedule_optimize",
            false,
        ));
    }

    Err(live_unsupported_message(
        "fabric_schedule_optimize",
        "live schedule optimization requires fetching item schedules across workspaces",
    ))
}

// 15. fabric_capacity_metrics
pub async fn handle_capacity_metrics(req: FabricCapacityMetricsRequest) -> Result<String, String> {
    let mut input = if let Some(raw) = req.input_json.as_deref() {
        serde_json::from_str::<CapacityMetricsInput>(raw)
            .map_err(|e| format!("invalid CapacityMetricsInput JSON: {e}"))?
    } else if req.sample == Some(true) {
        sample_capacity_metrics_input(Utc::now())
    } else {
        return Err(
            "fabric_capacity_metrics requires either `input_json` (a JSON-encoded CapacityMetricsInput) or `sample: true`"
                .to_string(),
        );
    };

    if let Some(sku) = req.sku.as_deref() {
        input.current_sku = parse_capacity_sku(sku)?;
    }

    let report = analyze_capacity_metrics(&input);
    Ok(report.to_json())
}

// 16. fabric_freshness_sla
pub async fn handle_freshness_sla(req: FabricFreshnessSlaRequest) -> Result<String, String> {
    let input = if let Some(raw) = req.input_json.as_deref() {
        serde_json::from_str::<FreshnessSlaInput>(raw)
            .map_err(|e| format!("invalid FreshnessSlaInput JSON: {e}"))?
    } else if req.sample == Some(true) {
        sample_freshness_sla_input(Utc::now())
    } else {
        return Err(
            "fabric_freshness_sla requires either `input_json` (rules, observations, optional fallback_events) or `sample: true`"
                .to_string(),
        );
    };

    let now = input.now_utc.unwrap_or_else(Utc::now);
    let report = evaluate_freshness_and_fallbacks(
        now,
        &input.rules,
        &input.observations,
        &input.fallback_events,
    );
    Ok(report.to_json())
}

// 17. fabric_tenant_audit
pub async fn handle_tenant_audit(req: FabricTenantAuditRequest) -> Result<String, String> {
    let mut input = if let Some(raw) = req.input_json.as_deref() {
        serde_json::from_str::<TenantGovernanceInput>(raw)
            .map_err(|e| format!("invalid TenantGovernanceInput JSON: {e}"))?
    } else if req.sample == Some(true) {
        sample_tenant_governance_input(Utc::now())
    } else {
        return Err(
            "fabric_tenant_audit requires either `input_json` (a JSON-encoded TenantGovernanceInput) or `sample: true`"
                .to_string(),
        );
    };

    if let Some(days) = req.stale_lookback_days {
        input.stale_lookback_days = days;
    }
    if let Some(days) = req.credential_warning_days {
        input.credential_warning_days = days;
    }

    let report = audit_tenant_governance(&input);
    Ok(report.to_json())
}

// 18. fabric_onelake_files
pub async fn handle_onelake_files(req: FabricOneLakeFilesRequest) -> Result<String, String> {
    let mut input = if let Some(raw) = req.input_json.as_deref() {
        serde_json::from_str::<OneLakeFilesInput>(raw)
            .map_err(|e| format!("invalid OneLakeFilesInput JSON: {e}"))?
    } else if req.sample == Some(true) {
        sample_onelake_files_input(Utc::now())
    } else {
        return Err(
            "fabric_onelake_files requires either `input_json` (workspace, lakehouse, entries, optional shortcuts) or `sample: true`"
                .to_string(),
        );
    };

    if let Some(ws) = req.workspace {
        input.workspace = ws;
    }
    if let Some(lh) = req.lakehouse {
        input.lakehouse = lh;
    }

    let report = analyze_onelake_files(
        &input.workspace,
        &input.lakehouse,
        &input.entries,
        &input.shortcuts,
    );
    Ok(report.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Answers one request like Fabric answers an accepted change: 202, no
    /// body, marked as gzip when the client asked for it. Returns the request.
    fn accepting_server() -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/jobs", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut seen = Vec::new();
            let mut buffer = [0; 1024];
            while !seen.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = stream.read(&mut buffer).unwrap();
                assert_ne!(n, 0, "the request ended early");
                seen.extend_from_slice(&buffer[..n]);
            }
            let request = String::from_utf8_lossy(&seen).to_ascii_lowercase();
            let packed = if request.contains("accept-encoding: gzip") {
                "Content-Encoding: gzip\r\n"
            } else {
                ""
            };
            write!(stream, "HTTP/1.1 202 Accepted\r\nLocation: https://x/instances/r1\r\n{packed}Connection: close\r\n\r\n").unwrap();
            request
        });
        (url, served)
    }

    #[test]
    fn an_accepted_change_with_an_empty_body_is_not_a_lost_answer() {
        let _ = rustls::crypto::ring::default_provider().install_default();
        let (url, served) = accepting_server();
        let request = HttpRequest {
            method: Method::Post,
            url,
            body: None,
            max_body_bytes: 1024,
        };
        let reply = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(ReqwestFabricTransport::new().unwrap().send(&request, "tok"))
            .unwrap();
        assert_eq!((reply.status, reply.body.as_str()), (202, ""));
        assert_eq!(reply.header("location"), Some("https://x/instances/r1"));
        assert!(served.join().unwrap().contains("content-length: "));
    }

    fn parse_json(text: &str) -> Value {
        serde_json::from_str(text).expect("handler must return valid JSON")
    }

    #[tokio::test]
    async fn inventory_sample_and_workspace_filter() {
        let all = handle_inventory(FabricInventoryRequest {
            sample: Some(true),
            workspace: None,
        })
        .await
        .expect("sample inventory");
        let v = parse_json(&all);
        let workspaces = v["workspaces"].as_array().expect("workspaces array");
        assert!(!workspaces.is_empty());

        let filtered = handle_inventory(FabricInventoryRequest {
            sample: Some(true),
            workspace: Some("Dev".to_string()),
        })
        .await
        .expect("filtered inventory");
        let fv = parse_json(&filtered);
        let fws = fv["workspaces"].as_array().expect("filtered workspaces");
        assert_eq!(fws.len(), 1);
    }

    #[tokio::test]
    async fn search_sample_literal_and_regex() {
        let res = handle_search(FabricSearchRequest {
            pattern: "orders".to_string(),
            regex: Some(false),
            case_sensitive: Some(false),
            sample: Some(true),
        })
        .await
        .expect("sample search");
        let v = parse_json(&res);
        assert!(v["total_matches"].as_u64().unwrap_or(0) > 0);

        let err = handle_search(FabricSearchRequest {
            pattern: "[unclosed".to_string(),
            regex: Some(true),
            case_sensitive: None,
            sample: Some(true),
        })
        .await
        .expect_err("invalid regex should error");
        assert!(err.contains("Invalid regular expression"));
    }

    #[tokio::test]
    async fn lineage_sample_json_and_mermaid() {
        let json_out = handle_lineage(FabricLineageRequest {
            item_id: None,
            format: Some("json".to_string()),
            sample: Some(true),
        })
        .await
        .expect("lineage json");
        let v = parse_json(&json_out);
        assert!(!v["edges"].as_array().expect("edges").is_empty());

        let mermaid_out = handle_lineage(FabricLineageRequest {
            item_id: Some("GoldLakehouse".to_string()),
            format: Some("mermaid".to_string()),
            sample: Some(true),
        })
        .await
        .expect("lineage mermaid");
        assert!(mermaid_out.starts_with("flowchart LR\n"));

        let err = handle_lineage(FabricLineageRequest {
            item_id: Some("does-not-exist".to_string()),
            format: None,
            sample: Some(true),
        })
        .await
        .expect_err("missing item should error");
        assert!(err.contains("not found"));
    }

    #[tokio::test]
    async fn hotspots_sample_returns_json() {
        let out = handle_hotspots(FabricHotspotsRequest { sample: Some(true) })
            .await
            .expect("sample hotspots");
        let v = parse_json(&out);
        assert!(v["findings"].is_array());
    }

    #[tokio::test]
    async fn preflight_sample_default_and_named_stages() {
        let out = handle_preflight(FabricPreflightRequest {
            from_stage: Some("Development".to_string()),
            to_stage: Some("Production".to_string()),
            sample: Some(true),
        })
        .await
        .expect("sample preflight");
        let v = parse_json(&out);
        assert_eq!(v["from_stage"], "Development");
        assert_eq!(v["to_stage"], "Production");
        assert!(!v["checks"].as_array().expect("checks").is_empty());
    }

    #[tokio::test]
    async fn table_health_sample_returns_lakehouses() {
        let out = handle_table_health(FabricTableHealthRequest { sample: Some(true) })
            .await
            .expect("sample table health");
        let v = parse_json(&out);
        let lhs = v["lakehouses"].as_array().expect("lakehouses");
        assert!(!lhs.is_empty());
    }

    #[tokio::test]
    async fn direct_lake_sample_returns_report() {
        let out = handle_direct_lake(FabricDirectLakeRequest { sample: Some(true) })
            .await
            .expect("sample direct lake");
        let v = parse_json(&out);
        assert!(v.is_object());
    }

    #[tokio::test]
    async fn delta_history_sample_returns_commits_and_evolution() {
        let out = handle_delta_history(FabricDeltaHistoryRequest {
            table: Some("orders".to_string()),
            sample: Some(true),
        })
        .await
        .expect("sample delta history");
        let v = parse_json(&out);
        assert!(v["history"]["commits"].is_array());
        assert!(v["sampleSchemaEvolution"].is_object());
    }

    #[tokio::test]
    async fn tsql_lint_warehouse_and_sql_endpoint() {
        let wh = handle_tsql_lint(FabricTsqlLintRequest {
            sql: "CREATE TABLE dbo.t (id INT IDENTITY(1,1));".to_string(),
            mode: Some("warehouse".to_string()),
        })
        .await
        .expect("warehouse lint");
        let wv = parse_json(&wh);
        assert_eq!(wv["mode"], "warehouse");
        assert!(wv["diagnosticCount"].as_u64().unwrap_or(0) > 0);

        let ep = handle_tsql_lint(FabricTsqlLintRequest {
            sql: "DELETE FROM dbo.orders;".to_string(),
            mode: Some("sql-endpoint".to_string()),
        })
        .await
        .expect("sql-endpoint lint");
        let ev = parse_json(&ep);
        assert_eq!(ev["mode"], "sql-endpoint");
        assert!(ev["errorCount"].as_u64().unwrap_or(0) > 0);

        let err = handle_tsql_lint(FabricTsqlLintRequest {
            sql: "SELECT 1;".to_string(),
            mode: Some("invalid".to_string()),
        })
        .await
        .expect_err("invalid mode should error");
        assert!(err.contains("unknown mode"));
    }

    #[tokio::test]
    async fn bpa_sample_returns_findings() {
        let out = handle_bpa(FabricBpaRequest { sample: Some(true) })
            .await
            .expect("sample bpa");
        let v = parse_json(&out);
        assert!(!v["findings"].as_array().expect("findings").is_empty());
    }

    fn column_request(sample: bool) -> FabricColumnImpactRequest {
        let (table, columns) = fabric_columns::sample_question();
        FabricColumnImpactRequest {
            table,
            column: columns[0].clone(),
            direction: None,
            repo: None,
            workspace: None,
            format: None,
            sample: Some(sample),
        }
    }

    #[tokio::test]
    async fn column_impact_sample_traces_chain() {
        let out = handle_column_impact(column_request(true), None)
            .await
            .expect("sample column impact");
        let v = parse_json(&out);
        let affected = v["affected"].as_array().expect("affected");
        for kind in ["view", "procedure", "measure", "visual"] {
            assert!(affected.iter().any(|h| h["kind"] == kind), "no {kind}");
        }
        assert!(affected.iter().all(|h| h["evidence"].is_string()));
        // Code built when it runs, a copy from outside Fabric, and a comment.
        assert_eq!(v["not_followed"].as_array().map(Vec::len), Some(3));
        assert!(
            !v["coverage"]["not_read"]
                .as_array()
                .expect("coverage")
                .is_empty()
        );

        let mut up = column_request(true);
        up.direction = Some("sources".into());
        up.format = Some("markdown".into());
        assert!(
            handle_column_impact(up, None)
                .await
                .expect("sources")
                .contains("SilverLakehouse")
        );
        let mut odd = column_request(true);
        odd.direction = Some("sideways".into());
        assert!(handle_column_impact(odd, None).await.is_err());
    }

    #[tokio::test]
    async fn column_impact_hides_values_on_lines_that_do_not_name_the_masked_column() {
        let project = tempfile::tempdir().expect("dir");
        let write = |path: &str, text: &str| {
            let path = project.path().join("fabric").join(path);
            std::fs::create_dir_all(path.parent().expect("folder")).expect("mkdir");
            std::fs::write(path, text).expect("write");
        };
        write(
            "Wh.Warehouse/.platform",
            r#"{"metadata": {"type": "Warehouse", "displayName": "Wh"}, "config": {"logicalId": "a"}}"#,
        );
        write(
            "Wh.Warehouse/people.sql",
            "CREATE TABLE dbo.people (ssn char(11), region varchar(9))",
        );
        // `ssn` is masked by the default rules.
        let case =
            "SELECT CASE p.ssn\n    WHEN '123-45-6789' THEN p.region\n  END AS r FROM dbo.people p";
        write(
            "Wh.Warehouse/v.sql",
            &format!("CREATE VIEW dbo.v AS {case}"),
        );
        write("scripts/case.sql", case);
        write(
            "scripts/list.sql",
            "SELECT p.region FROM dbo.people p\nWHERE p.ssn IN ('987-65-4321',\n '123-45-6789') AND p.region > ''",
        );
        for format in ["json", "markdown"] {
            let ask = FabricColumnImpactRequest {
                table: "dbo.people".into(),
                column: "region".into(),
                repo: Some("fabric".into()),
                format: Some(format.into()),
                ..column_request(false)
            };
            let root = Some(project.path().to_path_buf());
            let out = handle_column_impact(ask, root).await.expect("an answer");
            // Markdown escapes the brackets.
            let out = out.replace('\\', "");
            assert!(
                out.contains("case.sql") && out.contains("list.sql"),
                "{out}"
            );
            assert!(out.contains("[masked]"), "{out}");
            assert!(!out.contains("123-45") && !out.contains("987-65"), "{out}");
        }
    }

    #[tokio::test]
    async fn column_impact_reads_only_folders_inside_the_project() {
        let project = tempfile::tempdir().expect("dir");
        let outside = tempfile::tempdir().expect("dir");
        for (dir, sub) in [
            (&project, "fabric/Wh.Warehouse"),
            (&outside, "Wh.Warehouse"),
        ] {
            let item = dir.path().join(sub);
            std::fs::create_dir_all(&item).expect("mkdir");
            std::fs::write(
                item.join(".platform"),
                r#"{"metadata": {"type": "Warehouse", "displayName": "Wh"}, "config": {"logicalId": "a"}}"#,
            )
            .expect("write");
            std::fs::write(
                item.join("v.sql"),
                "CREATE TABLE dbo.t (a int)\nGO\nCREATE VIEW dbo.v AS SELECT a FROM dbo.t",
            )
            .expect("write");
        }
        let ask = |repo: &str| FabricColumnImpactRequest {
            table: "dbo.t".into(),
            column: "a".into(),
            repo: Some(repo.into()),
            ..column_request(false)
        };
        let root = Some(project.path().to_path_buf());
        let out = handle_column_impact(ask("fabric"), root.clone())
            .await
            .expect("inside");
        assert_eq!(parse_json(&out)["summary"]["breaks"], 1);
        let away = outside.path().to_str().expect("path").to_string();
        for repo in [away.as_str(), "..", "missing"] {
            assert!(
                handle_column_impact(ask(repo), root.clone()).await.is_err(),
                "{repo}"
            );
        }
        assert!(handle_column_impact(ask("fabric"), None).await.is_err());
    }

    #[tokio::test]
    async fn effective_access_sample_all_and_filtered() {
        let out = handle_effective_access(FabricEffectiveAccessRequest {
            principal: None,
            sample: Some(true),
        })
        .await
        .expect("sample effective access");
        let v = parse_json(&out);
        assert!(!v["principals"].as_array().expect("principals").is_empty());

        let filtered = handle_effective_access(FabricEffectiveAccessRequest {
            principal: Some("alice".to_string()),
            sample: Some(true),
        })
        .await
        .expect("filtered effective access");
        let fv = parse_json(&filtered);
        assert!(fv["principals"].is_array());
    }

    #[tokio::test]
    async fn maintenance_plan_sample_respects_retention_hours() {
        let out = handle_maintenance_plan(FabricMaintenancePlanRequest {
            retention_hours: Some(240),
            sample: Some(true),
        })
        .await
        .expect("sample maintenance plan");
        let v = parse_json(&out);
        assert_eq!(v["retention_hours"], 240);
        assert!(!v["candidates"].as_array().expect("candidates").is_empty());
    }

    #[tokio::test]
    async fn schedule_optimize_sample_returns_stagger_plan() {
        let out = handle_schedule_optimize(FabricScheduleOptimizeRequest { sample: Some(true) })
            .await
            .expect("sample schedule optimize");
        let v = parse_json(&out);
        assert!(!v["proposals"].as_array().expect("proposals").is_empty());
    }

    #[tokio::test]
    async fn missing_sample_without_token_returns_helpful_message() {
        // When FABRIC_TOKEN is unset, sample: Some(false) must return an actionable error.
        if std::env::var("FABRIC_TOKEN").is_ok() {
            return;
        }
        let err = handle_inventory(FabricInventoryRequest {
            sample: Some(false),
            workspace: None,
        })
        .await
        .expect_err("expected helpful error without token");
        assert!(err.contains("sample: true"));
        assert!(err.contains("FABRIC_TOKEN"));
    }

    #[tokio::test]
    async fn capacity_metrics_freshness_tenant_audit_and_onelake_files_sample() {
        let cap = handle_capacity_metrics(FabricCapacityMetricsRequest {
            input_json: None,
            sku: Some("F32".to_string()),
            sample: Some(true),
        })
        .await
        .expect("sample capacity metrics");
        let cap_v = parse_json(&cap);
        assert_eq!(cap_v["current_sku"], "F32");
        assert!(
            !cap_v["chargeback_by_workspace"]
                .as_array()
                .expect("chargeback_by_workspace")
                .is_empty()
        );

        let fresh = handle_freshness_sla(FabricFreshnessSlaRequest {
            input_json: None,
            sample: Some(true),
        })
        .await
        .expect("sample freshness sla");
        let fresh_v = parse_json(&fresh);
        assert_eq!(fresh_v["total_rules"], 3);
        assert_eq!(fresh_v["silent_zero_row_breaches"], 1);

        let audit = handle_tenant_audit(FabricTenantAuditRequest {
            input_json: None,
            stale_lookback_days: Some(30),
            credential_warning_days: Some(30),
            sample: Some(true),
        })
        .await
        .expect("sample tenant audit");
        let audit_v = parse_json(&audit);
        assert!(!audit_v["findings"].as_array().expect("findings").is_empty());

        let files = handle_onelake_files(FabricOneLakeFilesRequest {
            input_json: None,
            workspace: None,
            lakehouse: Some("lh_bronze".to_string()),
            sample: Some(true),
        })
        .await
        .expect("sample onelake files");
        let files_v = parse_json(&files);
        assert_eq!(files_v["lakehouse"], "lh_bronze");
        assert!(files_v["total_files"].as_u64().unwrap_or(0) >= 3);
    }
}
