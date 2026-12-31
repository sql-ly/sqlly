//! Read-only Microsoft Fabric inspection commands for `sqlly-cli`.
//!
//! Uses `sqlly-fabric` directly so CI pipelines, scripts, and terminal users
//! can inventory workspaces, check Delta table health (including V2 UUID
//! checkpoints and `_sidecars`), inspect Git integration status, browse
//! OneLake `Files/`, list capacities/folders/shortcuts, and export reports in
//! JSON, CSV, Markdown, or Mermaid format.

pub mod agents;
pub mod capacity;
pub mod devops;
pub mod discover;
pub mod governance;
pub mod models;
pub mod monitor;
pub mod onelake_ops;
pub mod schema;

use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::{DateTime, Duration, Utc};
use clap::{Args, Subcommand, ValueEnum};
use serde::{Deserialize, Serialize};
use sqlly_fabric::bpa::{bpa_to_csv, bpa_to_json, bpa_to_markdown, sample_bpa_report};
use sqlly_fabric::capacity_metrics::{
    CapacityMetricsInput, CapacitySku, CapacityWindowSample, ItemCuUsage, analyze_capacity_metrics,
};
use sqlly_fabric::clustering_advisor::{
    clustering_report_to_csv, clustering_report_to_json, clustering_report_to_markdown,
    sample_clustering_report,
};
use sqlly_fabric::column_lineage::export as column_export;
use sqlly_fabric::column_lineage::load::Material;
use sqlly_fabric::cross_env::{EnvIndex, FindingKind, workspace_envs};
use sqlly_fabric::definition::{DecodedDefinition, PartKind, decode_definition};

use crate::fabric_columns;

const MAX_PART_BYTES: usize = 8 * 1024 * 1024;
use sqlly_fabric::capacity::price::PriceSource;
use sqlly_fabric::capacity::sku::arm_region;
use sqlly_fabric::delta_log::LogLimits;
use sqlly_fabric::direct_lake::{
    audit_direct_lake, direct_lake_to_csv, direct_lake_to_json, direct_lake_to_markdown,
};
use sqlly_fabric::direct_lake_framing::{
    framing_to_csv, framing_to_json, framing_to_markdown, sample_framing_report,
};
use sqlly_fabric::duckdb_onelake::{OneLakeFileFormat, OneLakeTarget, generate_duckdb_query};
use sqlly_fabric::effective_access::{
    effective_access_to_csv, effective_access_to_json, effective_access_to_markdown,
    sample_effective_access_input, simulate_effective_access,
};
use sqlly_fabric::env_drift::{
    env_drift_to_csv, env_drift_to_json, env_drift_to_markdown, sample_env_drift_report,
};
use sqlly_fabric::evidence::declared_edges;
use sqlly_fabric::freshness_sla::{
    DirectLakeFallbackEvent, FreshnessSlaRule, TableCommitObservation,
    evaluate_freshness_and_fallbacks,
};
use sqlly_fabric::git_diff::{
    LiveGitItem, LocalGitItem, LocalGitPart, diff_workspace_vs_git, git_diff_to_json,
    git_diff_to_markdown, read_local_git_folder,
};
use sqlly_fabric::git_ops::{
    DeploymentPlanRequest, GitConflictPolicy, GitItemRef, GitOperationKind, GitOperationRequest,
    ScheduleApplyTarget, SelectiveDeployItem, plan_git_operation, plan_schedule_apply,
    plan_selective_deployment,
};
use sqlly_fabric::hotspots::{
    HotspotInput, analyze_hotspots, hotspots_to_csv, hotspots_to_json, hotspots_to_markdown,
};
use sqlly_fabric::insights::{
    active_requests_sql, exec_requests_history_sql, frequently_run_queries_sql,
    kql_ingestion_failures, kql_recent_queries, kql_table_details, long_running_queries_sql,
};
use sqlly_fabric::kql_ops::{
    diagnostic_tabs, kql_ops_to_csv, kql_ops_to_markdown, sample_eventhouse_ops,
};
use sqlly_fabric::lineage::LineageGraph;
use sqlly_fabric::maintenance_planner::{
    build_maintenance_plan, from_table_health, maintenance_plan_to_csv, maintenance_plan_to_ipynb,
    maintenance_plan_to_json, maintenance_plan_to_markdown,
};
use sqlly_fabric::onelake::{BinaryReply, OneLakeClient, OneLakeTransport};
use sqlly_fabric::onelake_files::{
    OneLakeFileEntry, OneLakeShortcutCheck, ShortcutHealthStatus, ShortcutTargetType,
    analyze_onelake_files,
};
use sqlly_fabric::pipeline_dag::{
    pipeline_dag_to_mermaid, sample_pipeline_waterfall, waterfall_to_csv, waterfall_to_json,
    waterfall_to_markdown,
};
use sqlly_fabric::preflight::{
    PreflightInput, preflight_to_csv, preflight_to_json, preflight_to_markdown, run_preflight,
};
use sqlly_fabric::rest::{FabricClient, FabricTransport, HttpReply, HttpRequest, Method, Sleeper};
use sqlly_fabric::run_ops::{
    RunOperationRequest, SqlEndpointTableRef, classify_spark_stderr, plan_run_operation,
};
use sqlly_fabric::sample::{sample_schedules, sample_tenant};
use sqlly_fabric::sample_delta::sample_lakehouse_logs;
use sqlly_fabric::schedule_optimizer::{
    sample_stagger_plan, stagger_plan_to_csv, stagger_plan_to_json, stagger_plan_to_markdown,
};
use sqlly_fabric::schedules::schedule_job_types;
use sqlly_fabric::schema_evolution::{
    sample_schema_evolution, schema_evolution_to_csv, schema_evolution_to_json,
    schema_evolution_to_markdown,
};
use sqlly_fabric::search::{
    SearchQuery, search_definitions, search_to_csv, search_to_json, search_to_markdown,
};
use sqlly_fabric::storage_breakdown::{
    StoragePrice, analyze_storage_breakdown, sample_storage_inputs, sample_storage_price,
    storage_breakdown_to_csv, storage_breakdown_to_json, storage_breakdown_to_markdown,
};
use sqlly_fabric::surface_export::{
    lineage_to_json, lineage_to_mermaid, schedules_to_csv, schedules_to_json, table_health_to_json,
};
use sqlly_fabric::tenant_drift::{
    BaselineItem, BaselineWorkspace, TENANT_BASELINE_SCHEMA_VERSION, TenantBaselineSnapshot,
    diff_tenant_snapshots, sample_tenant_baselines, tenant_drift_to_json, tenant_drift_to_markdown,
    tenant_drift_to_slack_json, tenant_drift_to_teams_json,
};
use sqlly_fabric::tenant_governance::{
    ActivityEventSummary, BcdrPostureRecord, CredentialExpiryRecord, CredentialKind,
    GatewayHealthRecord, TenantGovernanceInput, TenantSettingEntry, WorkspaceAsset,
    audit_tenant_governance,
};
use sqlly_fabric::time_travel::{
    delta_history_to_csv, delta_history_to_json, delta_history_to_markdown, preview_onelake_file,
    read_delta_history,
};
use sqlly_fabric::tmdl_explorer::{
    build_measure_dependency_graph, sample_semantic_model_graph, tmdl_to_json, tmdl_to_markdown,
    tmdl_to_mermaid,
};
use sqlly_fabric::var_matrix::{
    sample_variable_matrix, variable_matrix_to_csv, variable_matrix_to_json,
    variable_matrix_to_markdown,
};
use sqlly_fabric::vertipaq::{
    analyze_vertipaq, dax_diagnostic_queries, parse_vertipaq_dmv_json, sample_vertipaq_report,
    vertipaq_to_csv, vertipaq_to_markdown, xmla_endpoint_uri,
};
use sqlly_fabric::workspace_meta::{
    Capacity, Shortcut, WorkspaceFolder, list_onelake_files, normalize_files_path,
};
use sqlly_fabric::{FactSource, Inventory, Item, ItemType, ResourceKey};
use sqlly_intel::fabric_tsql::{FabricSqlMode, FabricTsqlSeverity, lint_fabric_tsql};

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
    Slack,
    Teams,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum DuckDbFileFormatArg {
    Parquet,
    Csv,
    Json,
    Auto,
}

impl From<DuckDbFileFormatArg> for OneLakeFileFormat {
    fn from(value: DuckDbFileFormatArg) -> Self {
        match value {
            DuckDbFileFormatArg::Parquet => Self::Parquet,
            DuckDbFileFormatArg::Csv => Self::Csv,
            DuckDbFileFormatArg::Json => Self::Json,
            DuckDbFileFormatArg::Auto => Self::Auto,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum FabricSqlModeArg {
    Warehouse,
    #[value(name = "sql-endpoint")]
    SqlEndpoint,
    Snapshot,
    #[value(name = "sql-database")]
    SqlDatabase,
}

impl From<FabricSqlModeArg> for FabricSqlMode {
    fn from(value: FabricSqlModeArg) -> Self {
        match value {
            FabricSqlModeArg::Warehouse => Self::Warehouse,
            FabricSqlModeArg::SqlEndpoint => Self::SqlAnalyticsEndpoint,
            FabricSqlModeArg::Snapshot => Self::WarehouseSnapshot,
            FabricSqlModeArg::SqlDatabase => Self::SqlDatabase,
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum DiffChannel {
    Markdown,
    Slack,
    Teams,
    Json,
}

#[derive(Args, Debug)]
pub struct SearchArgs {
    /// Literal text or regular expression to search for.
    #[arg(long)]
    pub query: String,
    /// Treat `--query` as a regular expression.
    #[arg(long)]
    pub regex: bool,
    /// Match case sensitively.
    #[arg(long)]
    pub case_sensitive: bool,
    /// Restrict search to a single workspace ID.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Restrict search to an environment (`dev`, `test`, `prod`).
    #[arg(long)]
    pub env: Option<String>,
    /// Restrict search to an item type (e.g. `Notebook`, `DataPipeline`, `SemanticModel`).
    #[arg(long, rename_all = "kebab-case")]
    pub item_type: Option<String>,
    /// Maximum number of matches to return.
    #[arg(long, default_value_t = 500)]
    pub max_matches: usize,
}

#[derive(Args, Debug)]
pub struct DeltaHistoryArgs {
    /// Workspace ID (required for live mode).
    #[arg(long)]
    pub workspace: Option<String>,
    /// Lakehouse item ID (required for live mode).
    #[arg(long)]
    pub lakehouse: Option<String>,
    /// Delta table name (e.g. `orders` or `dbo/orders`).
    #[arg(long, default_value = "orders")]
    pub table: String,
    /// Maximum commits to read.
    #[arg(long, default_value_t = 50)]
    pub max_commits: usize,
}

#[derive(Args, Debug)]
pub struct FilePreviewArgs {
    /// Workspace ID.
    #[arg(long)]
    pub workspace: String,
    /// Lakehouse item ID.
    #[arg(long)]
    pub item: String,
    /// Path relative to `Files/` (e.g. `raw/orders.parquet`).
    #[arg(long)]
    pub path: String,
    /// Maximum rows to return.
    #[arg(long, default_value_t = 50)]
    pub max_rows: usize,
}

#[derive(Args, Debug)]
pub struct PreflightArgs {
    /// Source stage display name (e.g. `Development`).
    #[arg(long, default_value = "Development")]
    pub from: String,
    /// Target stage display name (e.g. `Production`).
    #[arg(long, default_value = "Production")]
    pub to: String,
    /// Fail command with non-zero exit code on `error` (default) or `warn`.
    #[arg(long, default_value = "error")]
    pub fail_on: String,
}

#[derive(Args, Debug)]
pub struct DuckdbQueryArgs {
    /// Workspace ID or display name (defaults to sample workspace with `--sample`).
    #[arg(long)]
    pub workspace: Option<String>,
    /// Lakehouse ID or display name (defaults to sample lakehouse with `--sample`).
    #[arg(long)]
    pub lakehouse: Option<String>,
    /// Delta table name (mutually exclusive with `--files`; defaults to `orders` with `--sample`).
    #[arg(long)]
    pub table: Option<String>,
    /// Optional schema name for schema-enabled Lakehouses (e.g. `dbo`).
    #[arg(long)]
    pub schema: Option<String>,
    /// Path relative to `Files/` (e.g. `raw/orders/*.parquet`).
    #[arg(long)]
    pub files: Option<String>,
    /// File format when querying `Files/`: `parquet`, `csv`, `json`, or `auto`.
    #[arg(long, value_enum, default_value = "auto")]
    pub file_format: DuckDbFileFormatArg,
    /// Optional row limit (`LIMIT N`).
    #[arg(long)]
    pub limit: Option<usize>,
    /// Use DuckDB Azure `credential_chain` auth instead of explicit token placeholder.
    #[arg(long)]
    pub credential_chain: bool,
}

#[derive(Args, Debug)]
pub struct LintArgs {
    /// Path to a `.sql` file to lint.
    #[arg(long)]
    pub file: Option<PathBuf>,
    /// Inline SQL text to lint.
    #[arg(long)]
    pub sql: Option<String>,
    /// Target Fabric SQL mode: `warehouse` or `sql-endpoint`.
    #[arg(long, value_enum, default_value = "warehouse")]
    pub mode: FabricSqlModeArg,
    /// Exit with non-zero status if any error-level diagnostics are found.
    #[arg(long)]
    pub fail_on_error: bool,
}

#[derive(Args, Debug)]
pub struct VertipaqArgs {
    /// Fabric workspace display name (used to build the XMLA endpoint URI).
    #[arg(long)]
    pub workspace: Option<String>,
    /// Path to a JSON file exported from VertiPaq DMV queries (`$SYSTEM.DISCOVER_STORAGE_TABLE_COLUMNS`).
    #[arg(long, conflicts_with = "connection")]
    pub dmv_json: Option<PathBuf>,
    /// Measure the model of this saved Analysis Services or Power BI
    /// connection (name or id, see `connections list`). Read only.
    #[arg(long)]
    pub connection: Option<String>,
    /// Model to measure instead of the connection's own.
    #[arg(long, requires = "connection")]
    pub database: Option<String>,
}

/// Finds a saved connection by name or id, with another database if one is given.
pub type FindConnection = fn(&str, Option<String>) -> Result<sqlly_core::ConnectionProfile, String>;

/// The storage of a live model's columns, read through its connection.
async fn live_vertipaq(
    profile: sqlly_core::ConnectionProfile,
) -> Result<sqlly_fabric::vertipaq::VertiPaqModelReport, String> {
    if !profile.database_type.is_dax() {
        return Err(format!(
            "{} is not an Analysis Services or Power BI connection",
            profile.name
        ));
    }
    let columns = read_storage(&sqlly_services::Services::new(), &profile).await?;
    let model = profile.database.as_deref().unwrap_or(&profile.name);
    Ok(analyze_vertipaq(model, columns))
}

async fn read_storage(
    services: &sqlly_services::Services,
    profile: &sqlly_core::ConnectionProfile,
) -> Result<Vec<sqlly_fabric::vertipaq::VertiPaqColumnInput>, String> {
    use sqlly_intel::semantic_model::{CatalogRequest, ModelSection, answer};
    use sqlly_services::QueryEvent;
    let request = CatalogRequest::Section {
        section: ModelSection::Storage,
        refresh: false,
    };
    let mut run = services
        .queries
        .execute(profile, &request.to_text(), 256)
        .await
        .map_err(|e| e.to_string())?;
    let mut set = sqlly_core::MaterializedResultSet::default();
    while let Some(event) = run.events.recv().await {
        match event {
            QueryEvent::ResultSet { index: 0, columns } => set.columns = columns,
            QueryEvent::Rows { index: 0, rows } => set.rows.extend(rows),
            // What the server left out belongs on screen, not in the report.
            QueryEvent::Rows { rows, .. } => {
                for cell in rows.into_iter().flatten() {
                    if let sqlly_core::CellValue::String(note) = cell {
                        eprintln!("note: {note}");
                    }
                }
            }
            QueryEvent::SpillManifest { manifest } => {
                if let Some(first) = manifest.result_sets.first() {
                    set.rows = sqlly_services::take_spilled_rows(first)
                        .ok_or("the model's column list could not be read back")?;
                }
            }
            QueryEvent::Error { message } => return Err(message),
            QueryEvent::Cancelled => return Err("cancelled".into()),
            QueryEvent::Completed { .. } => break,
            _ => {}
        }
    }
    Ok(answer::storage_from_table(&set)
        .into_iter()
        .map(|c| sqlly_fabric::vertipaq::VertiPaqColumnInput {
            table_name: c.table,
            column_name: c.column,
            data_type: c.data_type,
            cardinality: c.cardinality.unwrap_or(0),
            data_bytes: c.data_bytes,
            dictionary_bytes: c.dictionary_bytes,
            hierarchy_bytes: c.hierarchy_bytes,
            // Column statistics cannot tell whether a report uses a column.
            is_referenced: true,
            encoding: Some(c.encoding).filter(|e| !e.is_empty()),
        })
        .collect())
}

/// Where column lineage reads definitions from. `--sample` is the third way.
#[derive(Args, Debug)]
pub struct ColumnSourceArgs {
    /// Read a Git folder that a Fabric workspace is connected to, instead of the service.
    #[arg(long, conflicts_with = "workspace")]
    pub repo: Option<PathBuf>,
    /// Read one live workspace, by ID or name (default: every workspace you can list).
    #[arg(long)]
    pub workspace: Option<String>,
    /// Most definitions to download in live mode.
    #[arg(long, default_value_t = 500)]
    pub max_items: usize,
    /// Add OpenLineage events (one event, a JSON array, or one event per line). Repeatable.
    #[arg(long, value_name = "FILE")]
    pub openlineage: Vec<PathBuf>,
    /// Say which item an ID in the definitions means, as ID=ItemName. Repeatable.
    #[arg(long, value_name = "ID=ITEM")]
    pub map: Vec<String>,
    /// Add a script of CREATE statements as a warehouse's or SQL endpoint's SQL, as ItemName=FILE. Repeatable.
    #[arg(long, value_name = "ITEM=FILE")]
    pub sql: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ColumnImpactArgs {
    /// Table, view or model table: `orders`, `dbo.orders` or `GoldLakehouse.dbo.orders`. Only `--sample` works without one.
    #[arg(long)]
    pub table: Option<String>,
    /// Column you want to drop or rename. Repeatable. Only `--sample` works without one.
    #[arg(long)]
    pub column: Vec<String>,
    /// Show where the column comes from instead of what depends on it.
    #[arg(long)]
    pub sources: bool,
    #[command(flatten)]
    pub source: ColumnSourceArgs,
    /// Exit non-zero if anything found depends on the column, or if nothing that was read names it.
    #[arg(long, conflicts_with = "sources")]
    pub fail_on_impact: bool,
    /// Exit non-zero if part of the picture is missing: unread items, any code that was not followed, tables that were not read and have a column of this name, or links known only by name. Also if nothing that was read names the column.
    #[arg(long)]
    pub fail_on_unknown: bool,
}

#[derive(Args, Debug)]
pub struct ColumnLineageArgs {
    #[command(flatten)]
    pub source: ColumnSourceArgs,
    /// Write OpenLineage JobEvents, one per line, instead of `--format`.
    #[arg(long)]
    pub as_openlineage: bool,
}

#[derive(Args, Debug)]
pub struct DiffArgs {
    /// Path to the baseline TenantBaselineSnapshot JSON file (optional with `--sample`).
    #[arg(long)]
    pub baseline: Option<PathBuf>,
    /// Path to the current TenantBaselineSnapshot JSON file (defaults to live/sample tenant when omitted).
    #[arg(long)]
    pub current: Option<PathBuf>,
    /// Notification/output channel: `markdown` (GitHub PR), `slack` (Block Kit), `teams` (Adaptive Card), or `json`.
    #[arg(long, value_enum)]
    pub channel: Option<DiffChannel>,
    /// Exit non-zero if any drift is detected.
    #[arg(long)]
    pub fail_on_drift: bool,
    /// Exit non-zero if regressions (new dev-in-prod refs, Direct Lake breaches, or schema drift) are detected.
    #[arg(long)]
    pub fail_on_regressions: bool,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum RunOpsActionArg {
    #[value(name = "trigger-pipeline")]
    TriggerPipeline,
    #[value(name = "trigger-notebook")]
    TriggerNotebook,
    #[value(name = "refresh-model")]
    RefreshModel,
    Cancel,
    Retry,
    #[value(name = "metadata-sync")]
    MetadataSync,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum GitOpKindArg {
    Commit,
    Update,
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, ValueEnum)]
pub enum GitConflictPolicyArg {
    #[value(name = "prefer-workspace")]
    PreferWorkspace,
    #[value(name = "prefer-remote")]
    PreferRemote,
    Abort,
}

impl From<GitConflictPolicyArg> for GitConflictPolicy {
    fn from(value: GitConflictPolicyArg) -> Self {
        match value {
            GitConflictPolicyArg::PreferWorkspace => Self::PreferWorkspace,
            GitConflictPolicyArg::PreferRemote => Self::PreferRemote,
            GitConflictPolicyArg::Abort => Self::Abort,
        }
    }
}

#[derive(Args, Debug)]
pub struct CapacityMetricsCmd {
    /// Path to a JSON file containing a `CapacityMetricsInput` bundle.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Optional F-SKU override (`F2`..`F2048`) when running with `--sample` or overriding input SKU.
    #[arg(long)]
    pub sku: Option<String>,
    /// Optional active hours per day override for PayG vs. Reserved Instance cost analysis.
    #[arg(long)]
    pub active_hours: Option<f64>,
    /// Without a region or a price here or in the input, no costs are shown.
    #[command(flatten)]
    pub price: capacity::PriceArgs,
}

#[derive(Args, Debug)]
pub struct RunOpsCmd {
    /// Path to a JSON file containing a `RunOperationRequest`.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Path to a Spark / Livy driver stderr log file to classify via `classify_spark_stderr`.
    #[arg(long)]
    pub stderr_file: Option<PathBuf>,
    /// Operation to plan when `--input` and `--stderr-file` are omitted.
    #[arg(long, value_enum)]
    pub action: Option<RunOpsActionArg>,
    /// Workspace ID for the planned operation.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Target item ID (pipeline, notebook, semantic model, SQL endpoint, or job item).
    #[arg(long)]
    pub item: Option<String>,
    /// Job instance ID (used with `--action cancel`).
    #[arg(long)]
    pub job_instance_id: Option<String>,
    /// Job type (used with `--action retry`, e.g. `Pipeline` or `RunNotebook`).
    #[arg(long, default_value = "Pipeline")]
    pub job_type: String,
    /// Semantic model refresh type (used with `--action refresh-model`, e.g. `full`, `automatic`).
    #[arg(long, default_value = "full")]
    pub refresh_type: String,
    /// Repeatable table names (`schema.table` or `table`) for `refresh-model` or `metadata-sync`.
    #[arg(long = "table")]
    pub tables: Vec<String>,
}

#[derive(Args, Debug)]
pub struct OnelakeFilesCmd {
    /// Path to a JSON file containing OneLake `Files/` entries and shortcut checks.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Optional workspace name/ID override.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Optional lakehouse name/ID override.
    #[arg(long)]
    pub lakehouse: Option<String>,
}

#[derive(Args, Debug)]
pub struct FreshnessCmd {
    /// Path to a JSON file containing freshness SLA rules, Delta commit observations, and optional Direct Lake fallback events.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Exit non-zero if any table freshness SLA rule is breached.
    #[arg(long)]
    pub fail_on_breach: bool,
}

#[derive(Args, Debug)]
pub struct TenantAuditCmd {
    /// Path to a JSON file containing a `TenantGovernanceInput` bundle.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Override stale item lookback window in days.
    #[arg(long)]
    pub stale_days: Option<i64>,
    /// Override Entra credential expiry warning window in days.
    #[arg(long)]
    pub credential_warning_days: Option<i64>,
}

#[derive(Args, Debug)]
pub struct GitOpsCmd {
    /// Path to a JSON file containing a `GitOperationRequest`.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Git operation to plan: `commit` (`commitToGit`) or `update` (`updateFromGit`).
    #[arg(long, value_enum, default_value = "commit")]
    pub op: GitOpKindArg,
    /// Workspace ID.
    #[arg(long)]
    pub workspace: Option<String>,
    /// Conflict resolution policy (`prefer-workspace`, `prefer-remote`, or `abort`).
    #[arg(long, value_enum, default_value = "abort")]
    pub conflict_policy: GitConflictPolicyArg,
    /// Commit message (used with `--op commit`).
    #[arg(long)]
    pub message: Option<String>,
    /// Workspace head commit hash.
    #[arg(long)]
    pub workspace_head: Option<String>,
    /// Remote commit hash (used with `--op update`).
    #[arg(long)]
    pub remote_commit: Option<String>,
    /// Repeatable item object IDs for selective commit.
    #[arg(long = "item")]
    pub items: Vec<String>,
}

#[derive(Args, Debug)]
pub struct DeployPlanCmd {
    /// Path to a JSON file containing a `DeploymentPlanRequest`.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Deployment pipeline ID.
    #[arg(long)]
    pub pipeline_id: Option<String>,
    /// Deployment pipeline display name.
    #[arg(long)]
    pub pipeline_name: Option<String>,
    /// Source stage ID.
    #[arg(long)]
    pub source_stage_id: Option<String>,
    /// Source stage name.
    #[arg(long)]
    pub source_stage_name: Option<String>,
    /// Target stage ID.
    #[arg(long)]
    pub target_stage_id: Option<String>,
    /// Target stage name.
    #[arg(long)]
    pub target_stage_name: Option<String>,
    /// Optional deployment note.
    #[arg(long)]
    pub note: Option<String>,
    /// Repeatable `schema.table` names for post-deploy smoke test queries.
    #[arg(long = "smoke-table")]
    pub smoke_tables: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ScheduleApplyCmd {
    /// Path to a JSON file containing a JSON array of `ScheduleApplyTarget` entries.
    #[arg(long)]
    pub input: Option<PathBuf>,
    /// Local time zone ID used when generating targets from `--sample` (default: `UTC`).
    #[arg(long, default_value = "UTC")]
    pub time_zone: String,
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
    Search(SearchArgs),
    /// Analyze Fabric capacity & CU hotspots (schedule storms, retry storms, runaway jobs, small-file tax, paused capacities).
    Hotspots,
    /// Read zero-CU Delta commit history and schema evolution directly from `_delta_log/*.json`.
    DeltaHistory(DeltaHistoryArgs),
    /// Preview a Parquet, CSV, JSONL, JSON, or text file from OneLake `Files/` at zero CU cost.
    FilePreview(FilePreviewArgs),
    /// Run a pre-promotion release gate across Deployment Pipeline stages (CI-friendly exit codes).
    Preflight(PreflightArgs),
    /// Audit Semantic Models for Direct Lake F-SKU guardrails and DirectQuery fallback risks.
    DirectLake {
        /// Fabric capacity SKU to evaluate against (e.g. `F2`, `F8`, `F32`, `F64`, `F128`).
        #[arg(long, default_value = "F64")]
        sku: String,
    },
    /// Generate a zero-CU DuckDB SQL query against OneLake Delta tables or Files/.
    DuckdbQuery(DuckdbQueryArgs),
    /// Lint T-SQL for Microsoft Fabric Warehouse and SQL Analytics Endpoint compatibility.
    Lint(LintArgs),
    /// Inspect Fabric Eventhouse / KQL Database operations and diagnostic queries.
    KqlOps {
        /// KQL database name for diagnostic query tabs (defaults to sample database name).
        #[arg(long)]
        database: Option<String>,
    },
    /// Analyze Semantic Model VertiPaq memory footprint, XMLA endpoint, and DAX diagnostics.
    Vertipaq(VertipaqArgs),
    /// Build a prioritized Delta Lake OPTIMIZE / V-ORDER / VACUUM maintenance plan or Jupyter notebook.
    MaintenancePlan {
        /// VACUUM retention window in hours.
        #[arg(long, default_value_t = 168)]
        retention_hours: u32,
        /// Emit a ready-to-import Fabric PySpark `.ipynb` notebook instead of a tabular report.
        #[arg(long)]
        ipynb: bool,
    },
    /// Audit Delta tables for Liquid Clustering opportunities, over-partitioning, and partition skew.
    Clustering,
    /// Break down OneLake active, time-travel, orphan-file, and Files/ storage costs.
    StorageCost {
        /// Your OneLake storage price per GB-month. Without it and --region, the sample's invented price is used.
        #[arg(long)]
        price_per_gb: Option<f64>,
        /// Azure region whose list price to read, such as westeurope.
        #[arg(long)]
        region: Option<String>,
        /// Currency of the price.
        #[arg(long, default_value = "USD")]
        currency: String,
    },
    /// Track Delta table schema evolution and flag breaking changes for downstream consumers.
    SchemaEvolution,
    /// Inspect Data Pipeline activity DAG, critical-path waterfall, and bottlenecks.
    PipelineDag,
    /// Audit Fabric Spark Environment runtime lifecycles and cross-stage library/property drift.
    EnvDrift,
    /// Inspect Variable Library overrides and Deployment Pipeline parameterization matrix.
    VarMatrix,
    /// Diff live Fabric workspace item definitions against a local Git repository checkout.
    GitDiff {
        /// Path to the local Git repository root containing Fabric `.platform` item folders.
        #[arg(long)]
        repo: Option<PathBuf>,
    },
    /// Explore Semantic Model TMDL tables, relationships, and DAX measure dependency graph.
    Tmdl,
    /// Audit Direct Lake Semantic Model framing freshness against Delta table commit versions.
    Framing,
    /// Show what breaks if a column is dropped or renamed: views, procedures, notebooks, pipelines, dataflows, models and reports.
    ColumnImpact(ColumnImpactArgs),
    /// Export the column lineage graph as JSON, CSV, Markdown, Mermaid or OpenLineage.
    ColumnLineage(ColumnLineageArgs),
    /// Run Tabular / Semantic Model Best Practice Analyzer (BPA) rules.
    Bpa,
    /// Simulate effective workspace, item, OneLake, and SQL GRANT/DENY access per principal.
    EffectiveAccess {
        /// Optional principal name/UPN substring filter.
        #[arg(long)]
        principal: Option<String>,
    },
    /// Optimize overlapping Fabric schedules into a staggered CU-smoothed plan.
    Stagger,
    /// Capture a TenantBaselineSnapshot JSON for drift detection in CI.
    Snapshot {
        /// Optional file path to write the snapshot JSON (writes to stdout if omitted).
        #[arg(long)]
        output: Option<PathBuf>,
    },
    /// Diff two TenantBaselineSnapshot files (or baseline vs live/sample tenant) for CI drift & regression alerts.
    Diff(DiffArgs),
    /// Analyze Fabric F-SKU capacity metrics, throttling windows, right-sizing, and workspace/domain chargeback.
    CapacityMetrics(Box<CapacityMetricsCmd>),
    /// Plan Fabric run operations (trigger, cancel, retry, metadata sync) or triage Spark/Livy driver stderr.
    RunOps(Box<RunOpsCmd>),
    /// Analyze OneLake `Files/` folder rollups, file formats, shortcut health, and zero-CU DuckDB SQL snippets.
    OnelakeFiles(Box<OnelakeFilesCmd>),
    /// Evaluate table data freshness SLAs and Direct Lake → DirectQuery fallback telemetry (with optional `--fail-on-breach`).
    Freshness(Box<FreshnessCmd>),
    /// Run a monthly Fabric tenant governance audit (settings, stale items, orphans, coverage, credentials, gateways, BCDR).
    TenantAudit(Box<TenantAuditCmd>),
    /// Build a dry-run Fabric Git `commitToGit` or `updateFromGit` REST operation plan.
    GitOps(Box<GitOpsCmd>),
    /// Build a selective Fabric Deployment Pipeline promotion plan with preflight gating and smoke tests.
    DeployPlan(Box<DeployPlanCmd>),
    /// Convert schedule optimizer stagger proposals into Fabric Job Scheduler `PATCH` plans.
    ScheduleApply(Box<ScheduleApplyCmd>),
    /// Finding Fabric items and the right way to connect to them.
    Discover(Box<discover::DiscoverArgs>),
    /// Warehouse scripting, schema compare, data checks and migration checks.
    Schema(Box<schema::SchemaArgs>),
    /// Live requests, query history, query cost and workspace monitoring.
    Monitor(Box<monitor::MonitorArgs>),
    /// Capacity state, prices, chargeback and cost estimates.
    Capacity(Box<capacity::CapacityArgs>),
    /// Mirroring status, storage use, lifecycle, retention and table metadata.
    OnelakeOps(Box<onelake_ops::OnelakeOpsArgs>),
    /// Git status and sync, deployment checks, jobs and alerts.
    Devops(Box<devops::DevopsArgs>),
    /// Permissions, labels, tenant settings and SQL audit logs.
    Governance(Box<governance::GovernanceArgs>),
    /// Fabric data agents, Fabric MCP servers and AI cost.
    Agents(Box<agents::AgentsArgs>),
    /// Model refreshes, statistics and Direct Lake checks.
    Models(Box<models::ModelsArgs>),
}

/// What the command groups in their own files need from the shared flags.
pub(crate) struct CmdContext {
    pub sample: bool,
    pub token: Option<String>,
    pub onelake_token: Option<String>,
    pub format: OutputFormat,
    pub now: DateTime<Utc>,
}

struct ReqwestTransport {
    client: reqwest::Client,
}

impl ReqwestTransport {
    fn new() -> Result<Self, String> {
        let client = reqwest::Client::builder()
            .user_agent("sqlly-cli")
            // Fabric marks its empty 202 answers as gzip; unpacking nothing
            // fails, and an accepted change would read as a lost answer.
            .no_gzip()
            // A followed redirect can send a change twice, or turn it into a
            // read that looks like success. Fabric's APIs do not redirect.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(15))
            .read_timeout(std::time::Duration::from_secs(60))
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

/// Loads what column lineage reads, from the sample, a Git folder or Fabric.
async fn column_material(
    source: &ColumnSourceArgs,
    sample: bool,
    token: &Option<String>,
) -> Result<Material, String> {
    let mut material = if sample {
        if source.repo.is_some() || source.workspace.is_some() {
            return Err("--sample cannot be combined with --repo or --workspace".into());
        }
        fabric_columns::from_sample()
    } else if let Some(dir) = &source.repo {
        fabric_columns::from_repo(dir)?
    } else {
        let bearer = require_token(token, "--token", "FABRIC_TOKEN")
            .map_err(|e| format!("{e}, or pass --repo to read a Git folder"))?;
        let transport = ReqwestTransport::new()?;
        let sleeper = TokioSleeper;
        let client = FabricClient::new(&transport, &sleeper, &bearer);
        fabric_columns::from_service(
            &client,
            source.workspace.as_deref(),
            source.max_items,
            |done, total| eprintln!("read {done} of {total} definitions"),
        )
        .await?
    };
    fabric_columns::add(
        &mut material,
        &fabric_columns::Extras {
            openlineage: source.openlineage.clone(),
            map: source.map.clone(),
            sql: source.sql.clone(),
        },
    )?;
    Ok(material)
}

pub async fn run(args: FabricArgs, find: FindConnection) -> i32 {
    let local = tokio::task::LocalSet::new();
    match local.run_until(run_async(args, find)).await {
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

/// The storage price to use: the one given, Azure's for `region`, or the
/// sample's.
async fn storage_price(
    entered: Option<f64>,
    region: Option<&str>,
    currency: &str,
) -> Result<StoragePrice, String> {
    let currency = currency.trim().to_ascii_uppercase();
    if let Some(per_gb_month) = entered {
        if !(per_gb_month.is_finite() && per_gb_month >= 0.0) {
            return Err("--price-per-gb must be zero or more".into());
        }
        return Ok(StoragePrice {
            per_gb_month,
            currency,
            region: region.map(arm_region).unwrap_or_default(),
            source: PriceSource::Entered,
        });
    }
    let Some(region) = region else {
        return Ok(sample_storage_price());
    };
    let retail = capacity::azure_prices(region, &currency, Utc::now()).await?;
    let per_gb_month = retail
        .onelake_storage()
        .ok_or("Azure lists no OneLake storage price for this region; pass --price-per-gb")?;
    Ok(StoragePrice {
        per_gb_month,
        currency: retail.currency,
        region: retail.region,
        source: PriceSource::RetailApi {
            fetched_at: retail.fetched_at,
        },
    })
}

async fn run_async(args: FabricArgs, find: FindConnection) -> Result<String, String> {
    let now = Utc::now();
    let ctx = CmdContext {
        sample: args.sample,
        token: args.token.clone(),
        onelake_token: args.onelake_token.clone(),
        format: args.format,
        now,
    };
    match args.command {
        FabricSubcommand::Discover(cmd) => discover::run(*cmd, &ctx).await,
        FabricSubcommand::Schema(cmd) => schema::run(*cmd, &ctx).await,
        FabricSubcommand::Monitor(cmd) => monitor::run(*cmd, &ctx).await,
        FabricSubcommand::Capacity(cmd) => capacity::run(*cmd, &ctx).await,
        FabricSubcommand::OnelakeOps(cmd) => onelake_ops::run(*cmd, &ctx).await,
        FabricSubcommand::Devops(cmd) => devops::run(*cmd, &ctx).await,
        FabricSubcommand::Governance(cmd) => governance::run(*cmd, &ctx).await,
        FabricSubcommand::Agents(cmd) => agents::run(*cmd, &ctx).await,
        FabricSubcommand::Models(cmd) => models::run(*cmd, &ctx).await,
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
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => Ok(table_health_to_json(&health, &lh_name)),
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
                OutputFormat::Json
                | OutputFormat::Csv
                | OutputFormat::Markdown
                | OutputFormat::Slack
                | OutputFormat::Teams => Ok(lineage_to_json(&graph, &inv)),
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
                OutputFormat::Json
                | OutputFormat::Markdown
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => Ok(schedules_to_json(&items, &inv)),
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

        FabricSubcommand::Search(SearchArgs {
            query,
            regex,
            case_sensitive,
            workspace,
            env,
            item_type,
            max_matches,
        }) => {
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
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => search_to_json(&report).map_err(|e| e.to_string()),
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
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => hotspots_to_json(&report).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::DeltaHistory(DeltaHistoryArgs {
            workspace,
            lakehouse,
            table,
            max_commits,
        }) => {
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
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => delta_history_to_json(&report).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::FilePreview(FilePreviewArgs {
            workspace,
            item,
            path,
            max_rows,
        }) => {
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

        FabricSubcommand::Preflight(PreflightArgs { from, to, fail_on }) => {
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
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => preflight_to_json(&report).map_err(|e| e.to_string())?,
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
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => direct_lake_to_json(&report).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::DuckdbQuery(DuckdbQueryArgs {
            workspace,
            lakehouse,
            table,
            schema,
            files,
            file_format,
            limit,
            credential_chain,
        }) => {
            let ws_id = match workspace {
                Some(w) => w,
                None if args.sample => "ws-sales-prod".into(),
                None => {
                    return Err(
                        "--workspace is required (or pass --sample for the Larkspur sample lakehouse)"
                            .into(),
                    );
                }
            };
            let lh_id = match lakehouse {
                Some(l) => l,
                None if args.sample => "lh-gold".into(),
                None => {
                    return Err(
                        "--lakehouse is required (or pass --sample for the Larkspur sample lakehouse)"
                            .into(),
                    );
                }
            };
            let target = if let Some(rel) = files {
                OneLakeTarget::FilesFolder {
                    workspace_id: ws_id,
                    lakehouse_id: lh_id,
                    relative_path: rel,
                    format: file_format.into(),
                }
            } else {
                let tbl = match table {
                    Some(t) => t,
                    None if args.sample => "orders".into(),
                    None => {
                        return Err(
                            "pass --table <name> or --files <path> (or --sample for default table `orders`)"
                                .into(),
                        );
                    }
                };
                OneLakeTarget::DeltaTable {
                    workspace_id: ws_id,
                    lakehouse_id: lh_id,
                    schema,
                    table: tbl,
                }
            };
            let spec = generate_duckdb_query(&target, limit, credential_chain)?;
            match args.format {
                OutputFormat::Markdown => Ok(format!(
                    "# Zero-CU DuckDB OneLake Query\n\n\
                     **ABFSS URI:** `{}`\n\
                     **Extensions:** {}\n\
                     **Summary:** {}\n\n\
                     ```sql\n{}\n```\n",
                    spec.abfss_uri,
                    spec.required_extensions.join(", "),
                    spec.summary,
                    spec.sql
                )),
                OutputFormat::Csv => Ok(format!(
                    "abfss_uri,extensions,summary\n\"{}\",\"{}\",\"{}\"\n",
                    spec.abfss_uri.replace('"', "\"\""),
                    spec.required_extensions.join(";").replace('"', "\"\""),
                    spec.summary.replace('"', "\"\""),
                )),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    serde_json::to_string_pretty(&spec).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::Lint(LintArgs {
            file,
            sql,
            mode,
            fail_on_error,
        }) => {
            let (source_label, sql_text) = if let Some(inline) = sql {
                ("inline".to_string(), inline)
            } else if let Some(path) = file {
                let content = std::fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                (path.display().to_string(), content)
            } else if args.sample {
                (
                    "sample.sql".to_string(),
                    "CREATE TABLE dbo.orders (\n    order_id INT IDENTITY(1,1) PRIMARY KEY,\n    total DECIMAL(18,2)\n);\nMERGE dbo.orders AS t USING dbo.staging AS s ON t.order_id = s.order_id WHEN MATCHED THEN UPDATE SET t.total = s.total;\n".to_string(),
                )
            } else {
                return Err("pass --file <path>, --sql <text>, or --sample".into());
            };
            let fabric_mode: FabricSqlMode = mode.into();
            let diags = lint_fabric_tsql(&sql_text, fabric_mode);
            let error_count = diags
                .iter()
                .filter(|d| matches!(d.severity, FabricTsqlSeverity::Error))
                .count();
            let warning_count = diags.len() - error_count;
            let mode_label = match fabric_mode {
                FabricSqlMode::Warehouse => "warehouse",
                FabricSqlMode::SqlAnalyticsEndpoint => "sql-endpoint",
                FabricSqlMode::WarehouseSnapshot => "snapshot",
                FabricSqlMode::SqlDatabase => "sql-database",
            };
            let out = match args.format {
                OutputFormat::Markdown => {
                    let mut md = format!(
                        "# Fabric T-SQL Compatibility Lint (`{source_label}`)\n\n\
                         **Mode:** `{mode_label}` | **Errors:** {error_count} | **Warnings:** {warning_count}\n\n"
                    );
                    if diags.is_empty() {
                        md.push_str("No compatibility issues found.\n");
                    } else {
                        md.push_str("| Severity | Code | Line:Col | Message | Suggestion |\n|---|---|---|---|---|\n");
                        for d in &diags {
                            let sev = match d.severity {
                                FabricTsqlSeverity::Error => "error",
                                FabricTsqlSeverity::Warning => "warning",
                            };
                            let sug = d.suggestion.as_deref().unwrap_or("");
                            md.push_str(&format!(
                                "| {sev} | `{}` | {}:{} | {} | {} |\n",
                                d.code, d.line, d.column, d.message, sug
                            ));
                        }
                    }
                    md
                }
                OutputFormat::Csv => {
                    let mut csv_out =
                        String::from("severity,code,line,column,message,suggestion\n");
                    for d in &diags {
                        let sev = match d.severity {
                            FabricTsqlSeverity::Error => "error",
                            FabricTsqlSeverity::Warning => "warning",
                        };
                        let sug = d.suggestion.as_deref().unwrap_or("");
                        csv_out.push_str(&format!(
                            "{sev},{},{},{},\"{}\",\"{}\"\n",
                            d.code,
                            d.line,
                            d.column,
                            d.message.replace('"', "\"\""),
                            sug.replace('"', "\"\""),
                        ));
                    }
                    csv_out
                }
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    let items: Vec<_> = diags
                        .iter()
                        .map(|d| {
                            serde_json::json!({
                                "code": d.code,
                                "severity": match d.severity {
                                    FabricTsqlSeverity::Error => "error",
                                    FabricTsqlSeverity::Warning => "warning",
                                },
                                "line": d.line,
                                "column": d.column,
                                "start": d.start,
                                "end": d.end,
                                "message": d.message,
                                "suggestion": d.suggestion,
                            })
                        })
                        .collect();
                    let payload = serde_json::json!({
                        "source": source_label,
                        "mode": mode_label,
                        "errorCount": error_count,
                        "warningCount": warning_count,
                        "diagnostics": items,
                    });
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())?
                }
            };
            if fail_on_error && error_count > 0 {
                println!("{out}");
                return Err(format!(
                    "Fabric T-SQL lint failed with {error_count} error(s) and {warning_count} warning(s)"
                ));
            }
            Ok(out)
        }

        FabricSubcommand::KqlOps { database } => {
            if !args.sample {
                return Err(
                    "CLI kql-ops currently requires --sample (or use Fabric Studio UI for live Eventhouse sweeps)"
                        .into(),
                );
            }
            let overview = sample_eventhouse_ops();
            let db_name = database.unwrap_or_else(|| overview.database_name.clone());
            let tabs = diagnostic_tabs(&db_name);
            match args.format {
                OutputFormat::Csv => Ok(kql_ops_to_csv(&overview)),
                OutputFormat::Markdown => {
                    let mut md = kql_ops_to_markdown(&overview);
                    md.push_str(&format!("\n## Diagnostic KQL Tabs (`{db_name}`)\n\n"));
                    for tab in &tabs {
                        md.push_str(&format!(
                            "### {} (`{}`)\n{}\n\n```kql\n{}\n```\n\n",
                            tab.title, tab.id, tab.description, tab.kql
                        ));
                    }
                    Ok(md)
                }
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    let payload = serde_json::json!({
                        "overview": overview,
                        "database": db_name,
                        "diagnosticTabs": tabs,
                    });
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::Vertipaq(VertipaqArgs {
            workspace,
            dmv_json,
            connection,
            database,
        }) => {
            let live = connection.is_some();
            let report = if let Some(connection) = connection {
                Box::pin(live_vertipaq(find(&connection, database)?)).await?
            } else if let Some(path) = dmv_json {
                let raw = std::fs::read_to_string(&path)
                    .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
                let cols = parse_vertipaq_dmv_json(&raw)?;
                let model_name = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("SemanticModel");
                analyze_vertipaq(model_name, cols)
            } else if args.sample {
                sample_vertipaq_report()
            } else {
                return Err("pass --connection <name>, --dmv-json <path> or --sample".into());
            };
            // A live model already has an address; its workspace is not guessed.
            let xmla = workspace
                .or_else(|| (!live).then(|| "Sales Prod".to_string()))
                .map(|name| xmla_endpoint_uri(&name));
            let dax_queries = dax_diagnostic_queries();
            match args.format {
                OutputFormat::Csv => Ok(vertipaq_to_csv(&report)),
                OutputFormat::Markdown => {
                    let mut md = vertipaq_to_markdown(&report);
                    if let Some(xmla) = &xmla {
                        md.push_str(&format!("\n## XMLA Endpoint\n\n`{xmla}`\n"));
                    }
                    md.push_str("\n## DAX / DMV Diagnostic Queries\n\n");
                    for q in &dax_queries {
                        md.push_str(&format!(
                            "### {} (`{}`)\n{}\n\n```dax\n{}\n```\n\n",
                            q.title, q.id, q.description, q.query
                        ));
                    }
                    Ok(md)
                }
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    let payload = serde_json::json!({
                        "report": report,
                        "xmlaEndpoint": xmla,
                        "daxDiagnosticQueries": dax_queries,
                    });
                    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::MaintenancePlan {
            retention_hours,
            ipynb,
        } => {
            if !args.sample {
                return Err(
                    "CLI maintenance-plan currently requires --sample (or use Fabric Studio UI for live lakehouse logs)"
                        .into(),
                );
            }
            let plan = build_sample_maintenance_plan(now, retention_hours).await;
            if ipynb {
                return Ok(maintenance_plan_to_ipynb(&plan));
            }
            match args.format {
                OutputFormat::Csv => Ok(maintenance_plan_to_csv(&plan)),
                OutputFormat::Markdown => Ok(maintenance_plan_to_markdown(&plan)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => maintenance_plan_to_json(&plan).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::Clustering => {
            if !args.sample {
                return Err("CLI clustering currently requires --sample".into());
            }
            let report = sample_clustering_report();
            match args.format {
                OutputFormat::Csv => Ok(clustering_report_to_csv(&report)),
                OutputFormat::Markdown => Ok(clustering_report_to_markdown(&report)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    clustering_report_to_json(&report).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::StorageCost {
            price_per_gb,
            region,
            currency,
        } => {
            if !args.sample {
                return Err("CLI storage-cost currently requires --sample".into());
            }
            let price = storage_price(price_per_gb, region.as_deref(), &currency).await?;
            let report = analyze_storage_breakdown(&sample_storage_inputs(), Some(&price));
            match args.format {
                OutputFormat::Csv => Ok(storage_breakdown_to_csv(&report)),
                OutputFormat::Markdown => Ok(storage_breakdown_to_markdown(&report)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    storage_breakdown_to_json(&report).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::SchemaEvolution => {
            if !args.sample {
                return Err("CLI schema-evolution currently requires --sample".into());
            }
            let timeline = sample_schema_evolution();
            match args.format {
                OutputFormat::Csv => Ok(schema_evolution_to_csv(&timeline)),
                OutputFormat::Markdown => Ok(schema_evolution_to_markdown(&timeline)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    schema_evolution_to_json(&timeline).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::PipelineDag => {
            if !args.sample {
                return Err("CLI pipeline-dag currently requires --sample".into());
            }
            let (dag, waterfall) = sample_pipeline_waterfall();
            match args.format {
                OutputFormat::Mermaid => Ok(pipeline_dag_to_mermaid(&dag)),
                OutputFormat::Csv => Ok(waterfall_to_csv(&waterfall)),
                OutputFormat::Markdown => Ok(waterfall_to_markdown(&waterfall)),
                OutputFormat::Json | OutputFormat::Slack | OutputFormat::Teams => {
                    Ok(waterfall_to_json(&waterfall))
                }
            }
        }

        FabricSubcommand::EnvDrift => {
            if !args.sample {
                return Err("CLI env-drift currently requires --sample".into());
            }
            let report = sample_env_drift_report();
            match args.format {
                OutputFormat::Csv => Ok(env_drift_to_csv(&report)),
                OutputFormat::Markdown => Ok(env_drift_to_markdown(&report)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => Ok(env_drift_to_json(&report)),
            }
        }

        FabricSubcommand::VarMatrix => {
            if !args.sample {
                return Err("CLI var-matrix currently requires --sample".into());
            }
            let matrix = sample_variable_matrix();
            match args.format {
                OutputFormat::Csv => Ok(variable_matrix_to_csv(&matrix)),
                OutputFormat::Markdown => Ok(variable_matrix_to_markdown(&matrix)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => Ok(variable_matrix_to_json(&matrix)),
            }
        }

        FabricSubcommand::GitDiff { repo } => {
            if !args.sample {
                return Err(
                    "CLI git-diff currently requires --sample (with optional --repo <path>)".into(),
                );
            }
            let sample = sample_tenant(now);
            let live: Vec<LiveGitItem> = sample
                .definitions
                .iter()
                .filter_map(|(key, raw)| {
                    let item = sample.inventory.items.iter().find(|i| &i.key == key)?;
                    Some(LiveGitItem {
                        key: key.clone(),
                        display_name: item.display_name.clone(),
                        item_type: item.item_type.clone(),
                        definition: decode_definition(raw, MAX_PART_BYTES),
                    })
                })
                .collect();
            let (local, skipped) = if let Some(repo_path) = repo {
                let folder = read_local_git_folder(&repo_path)?;
                (folder.items, folder.skipped)
            } else {
                (build_demo_local_git_items(&live), Vec::new())
            };
            let mut diff = diff_workspace_vs_git(&live, &local, &[]);
            diff.skipped = skipped;
            match args.format {
                OutputFormat::Markdown => Ok(git_diff_to_markdown(&diff)),
                OutputFormat::Json
                | OutputFormat::Csv
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => Ok(git_diff_to_json(&diff)),
            }
        }

        FabricSubcommand::Tmdl => {
            if !args.sample {
                return Err("CLI tmdl currently requires --sample".into());
            }
            let graph = sample_semantic_model_graph();
            let deps = build_measure_dependency_graph(&graph);
            match args.format {
                OutputFormat::Mermaid => Ok(tmdl_to_mermaid(&graph, &deps)),
                OutputFormat::Markdown => Ok(tmdl_to_markdown(&graph, &deps)),
                OutputFormat::Json
                | OutputFormat::Csv
                | OutputFormat::Slack
                | OutputFormat::Teams => tmdl_to_json(&graph, &deps).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::Framing => {
            if !args.sample {
                return Err("CLI framing currently requires --sample".into());
            }
            let report = sample_framing_report();
            match args.format {
                OutputFormat::Csv => Ok(framing_to_csv(&report)),
                OutputFormat::Markdown => Ok(framing_to_markdown(&report)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => framing_to_json(&report).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::ColumnImpact(cmd) => {
            if matches!(
                args.format,
                OutputFormat::Mermaid | OutputFormat::Slack | OutputFormat::Teams
            ) {
                return Err("column-impact writes json, csv or markdown".into());
            }
            let (table, columns) = match (cmd.table, cmd.column) {
                (None, none) if none.is_empty() && args.sample => fabric_columns::sample_question(),
                (Some(table), columns) if !columns.is_empty() => (table, columns),
                _ => return Err("column-impact needs --table and --column".into()),
            };
            let material = Box::pin(column_material(&cmd.source, args.sample, &args.token)).await?;
            let graph = fabric_columns::graph(&material, &|| false)?;
            if let Some(note) = graph.masking_note() {
                eprintln!("Warning: {note}");
            }
            let answer = fabric_columns::ask(&graph, &table, &columns, cmd.sources)?;
            let out = match args.format {
                OutputFormat::Csv => answer.csv(),
                OutputFormat::Markdown => answer.markdown(),
                _ => answer.json(),
            };
            let unnamed = answer.unnamed();
            if (cmd.fail_on_impact || cmd.fail_on_unknown) && !unnamed.is_empty() {
                println!("{out}");
                return Err(format!(
                    "column impact check failed: nothing that was read names {}; check the spelling",
                    unnamed.join(", ")
                ));
            }
            if cmd.fail_on_impact && answer.found_impact() {
                println!("{out}");
                return Err("column impact check failed: something depends on the column".into());
            }
            if cmd.fail_on_unknown && answer.has_unknowns() {
                println!("{out}");
                return Err("column impact check failed: part of the picture is missing".into());
            }
            Ok(out)
        }

        FabricSubcommand::ColumnLineage(cmd) => {
            let material = Box::pin(column_material(&cmd.source, args.sample, &args.token)).await?;
            let graph = fabric_columns::graph(&material, &|| false)?;
            if let Some(note) = graph.masking_note() {
                eprintln!("Warning: {note}");
            }
            if cmd.as_openlineage {
                return Ok(column_export::openlineage_ndjson(&graph, &now.to_rfc3339())
                    .trim_end()
                    .to_string());
            }
            match args.format {
                OutputFormat::Json => Ok(format!("{:#}", column_export::graph_json(&graph))),
                OutputFormat::Csv => Ok(column_export::graph_csv(&graph)),
                OutputFormat::Markdown => Ok(column_export::graph_markdown(&graph)),
                OutputFormat::Mermaid => Ok(column_export::graph_mermaid(&graph)),
                OutputFormat::Slack | OutputFormat::Teams => {
                    Err("column-lineage writes json, csv, markdown or mermaid".into())
                }
            }
        }

        FabricSubcommand::Bpa => {
            if !args.sample {
                return Err("CLI bpa currently requires --sample".into());
            }
            let report = sample_bpa_report();
            match args.format {
                OutputFormat::Csv => Ok(bpa_to_csv(&report)),
                OutputFormat::Markdown => Ok(bpa_to_markdown(&report)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => bpa_to_json(&report).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::EffectiveAccess { principal } => {
            if !args.sample {
                return Err("CLI effective-access currently requires --sample".into());
            }
            let input = sample_effective_access_input();
            let matrix = simulate_effective_access(&input, principal.as_deref());
            match args.format {
                OutputFormat::Csv => Ok(effective_access_to_csv(&matrix)),
                OutputFormat::Markdown => Ok(effective_access_to_markdown(&matrix)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => {
                    effective_access_to_json(&matrix).map_err(|e| e.to_string())
                }
            }
        }

        FabricSubcommand::Stagger => {
            if !args.sample {
                return Err("CLI stagger currently requires --sample".into());
            }
            let plan = sample_stagger_plan();
            match args.format {
                OutputFormat::Csv => Ok(stagger_plan_to_csv(&plan)),
                OutputFormat::Markdown => Ok(stagger_plan_to_markdown(&plan)),
                OutputFormat::Json
                | OutputFormat::Mermaid
                | OutputFormat::Slack
                | OutputFormat::Teams => stagger_plan_to_json(&plan).map_err(|e| e.to_string()),
            }
        }

        FabricSubcommand::Snapshot { output } => {
            let snapshot = if args.sample {
                let sample = sample_tenant(now);
                snapshot_from_inventory(&sample.inventory, "Larkspur Sample Tenant", now)
            } else {
                let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
                let transport = ReqwestTransport::new()?;
                let sleeper = TokioSleeper;
                let client = FabricClient::new(&transport, &sleeper, &bearer);
                let inv = client
                    .load_inventory(now)
                    .await
                    .map_err(|e| e.to_string())?;
                snapshot_from_inventory(&inv, "Fabric Tenant", now)
            };
            let json = serde_json::to_string_pretty(&snapshot).map_err(|e| e.to_string())?;
            if let Some(path) = output {
                std::fs::write(&path, &json)
                    .map_err(|e| format!("failed to write {}: {e}", path.display()))?;
                Ok(format!(
                    "wrote tenant baseline snapshot to {}",
                    path.display()
                ))
            } else {
                Ok(json)
            }
        }

        FabricSubcommand::Diff(DiffArgs {
            baseline,
            current,
            channel,
            fail_on_drift,
            fail_on_regressions,
        }) => {
            let (base_snap, curr_snap) = match (baseline, current) {
                (Some(base_path), Some(curr_path)) => (
                    read_snapshot_file(&base_path)?,
                    read_snapshot_file(&curr_path)?,
                ),
                (Some(base_path), None) => {
                    let base = read_snapshot_file(&base_path)?;
                    let curr = if args.sample {
                        let sample = sample_tenant(now);
                        snapshot_from_inventory(&sample.inventory, "Larkspur Sample Tenant", now)
                    } else {
                        let bearer = require_token(&args.token, "--token", "FABRIC_TOKEN")?;
                        let transport = ReqwestTransport::new()?;
                        let sleeper = TokioSleeper;
                        let client = FabricClient::new(&transport, &sleeper, &bearer);
                        let inv = client
                            .load_inventory(now)
                            .await
                            .map_err(|e| e.to_string())?;
                        snapshot_from_inventory(&inv, "Fabric Tenant", now)
                    };
                    (base, curr)
                }
                (None, Some(curr_path)) if args.sample => {
                    let (base, _) = sample_tenant_baselines();
                    (base, read_snapshot_file(&curr_path)?)
                }
                (None, None) if args.sample => sample_tenant_baselines(),
                _ => {
                    return Err(
                        "--baseline <path> is required (or pass --sample for a built-in tenant drift demo)"
                            .into(),
                    );
                }
            };
            let report = diff_tenant_snapshots(&base_snap, &curr_snap);
            let resolved_channel = channel.unwrap_or(match args.format {
                OutputFormat::Markdown => DiffChannel::Markdown,
                OutputFormat::Slack => DiffChannel::Slack,
                OutputFormat::Teams => DiffChannel::Teams,
                OutputFormat::Json | OutputFormat::Csv | OutputFormat::Mermaid => DiffChannel::Json,
            });
            let out = match resolved_channel {
                DiffChannel::Markdown => tenant_drift_to_markdown(&report),
                DiffChannel::Slack => tenant_drift_to_slack_json(&report),
                DiffChannel::Teams => tenant_drift_to_teams_json(&report),
                DiffChannel::Json => tenant_drift_to_json(&report),
            };
            if fail_on_regressions && report.has_regressions {
                println!("{out}");
                return Err(format!("tenant drift check failed: {}", report.headline));
            }
            if fail_on_drift && report.has_drift {
                println!("{out}");
                return Err(format!("tenant drift check failed: {}", report.headline));
            }
            Ok(out)
        }
        FabricSubcommand::CapacityMetrics(cmd) => {
            let mut input = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<CapacityMetricsInput>(&raw)
                    .map_err(|e| format!("invalid CapacityMetricsInput JSON: {e}"))?
            } else if args.sample {
                sample_capacity_metrics_input(Utc::now())
            } else {
                return Err(
                    "pass --input <json> with a CapacityMetricsInput bundle or --sample to run against synthetic Larkspur metrics".to_string(),
                );
            };
            if let Some(sku_str) = &cmd.sku {
                input.current_sku = parse_capacity_sku(sku_str)?;
            }
            if let Some(hours) = cmd.active_hours {
                input.active_hours_per_day = Some(hours);
            }
            if cmd.price.price.is_some() || cmd.price.region.is_some() {
                let priced = capacity::resolve_price(
                    cmd.price.price,
                    cmd.price.region.as_deref(),
                    &cmd.price.currency,
                    args.sample,
                    Utc::now(),
                )
                .await?;
                if let Some(retail) = &priced.retail {
                    input.storage_per_gb_month = retail.onelake_storage();
                    input.reserved_per_cu_hour = retail
                        .reservations()
                        .iter()
                        .find(|t| t.years == 1)
                        .map(|t| t.per_cu_hour());
                } else {
                    // The input's other prices only fit its own currency,
                    // which was USD before inputs named one.
                    let before = input.price.as_ref().map_or("USD", |p| p.currency.as_str());
                    if !before.eq_ignore_ascii_case(&priced.price.currency) {
                        input.storage_per_gb_month = None;
                        input.reserved_per_cu_hour = None;
                    }
                }
                input.price = Some(priced.price);
            }
            let report = analyze_capacity_metrics(&input);
            Ok(match args.format {
                OutputFormat::Markdown => report.to_markdown(),
                OutputFormat::Csv => report.to_csv(),
                _ => report.to_json(),
            })
        }
        FabricSubcommand::RunOps(cmd) => {
            if let Some(stderr_path) = &cmd.stderr_file {
                let stderr_text = std::fs::read_to_string(stderr_path)
                    .map_err(|e| format!("failed reading {}: {e}", stderr_path.display()))?;
                let diag = classify_spark_stderr(&stderr_text);
                return Ok(match args.format {
                    OutputFormat::Markdown => format_spark_diagnosis_markdown(&diag),
                    OutputFormat::Csv => format_spark_diagnosis_csv(&diag),
                    _ => serde_json::to_string_pretty(&diag).unwrap_or_else(|_| "{}".into()),
                });
            }

            let req = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<RunOperationRequest>(&raw)
                    .map_err(|e| format!("invalid RunOperationRequest JSON: {e}"))?
            } else {
                build_run_ops_request(&cmd, args.sample)?
            };
            let plan = plan_run_operation(&req);
            Ok(match args.format {
                OutputFormat::Markdown => format_run_plan_markdown(&plan),
                OutputFormat::Csv => format_run_plan_csv(&plan),
                _ => serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".into()),
            })
        }
        FabricSubcommand::OnelakeFiles(cmd) => {
            let mut input = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<OneLakeFilesInput>(&raw)
                    .map_err(|e| format!("invalid OneLakeFilesInput JSON: {e}"))?
            } else if args.sample {
                sample_onelake_files_input(Utc::now())
            } else {
                return Err(
                    "pass --input <json> with OneLake Files/ entries or --sample to run against synthetic Larkspur files".to_string(),
                );
            };
            if let Some(ws) = &cmd.workspace {
                input.workspace = ws.clone();
            }
            if let Some(lh) = &cmd.lakehouse {
                input.lakehouse = lh.clone();
            }
            let report = analyze_onelake_files(
                &input.workspace,
                &input.lakehouse,
                &input.entries,
                &input.shortcuts,
            );
            Ok(match args.format {
                OutputFormat::Markdown => report.to_markdown(),
                OutputFormat::Csv => report.to_csv(),
                _ => report.to_json(),
            })
        }
        FabricSubcommand::Freshness(cmd) => {
            let input = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<FreshnessSlaInput>(&raw)
                    .map_err(|e| format!("invalid FreshnessSlaInput JSON: {e}"))?
            } else if args.sample {
                sample_freshness_sla_input(Utc::now())
            } else {
                return Err(
                    "pass --input <json> with freshness SLA rules and observations or --sample to run against synthetic Larkspur data".to_string(),
                );
            };
            let now = input.now_utc.unwrap_or_else(Utc::now);
            let report = evaluate_freshness_and_fallbacks(
                now,
                &input.rules,
                &input.observations,
                &input.fallback_events,
            );
            let out = match args.format {
                OutputFormat::Markdown => report.to_markdown(),
                OutputFormat::Csv => report.to_csv(),
                _ => report.to_json(),
            };
            if cmd.fail_on_breach && report.breached_rules > 0 {
                println!("{out}");
                return Err(format!(
                    "freshness SLA check failed: {} of {} rule(s) breached ({} silent zero-row)",
                    report.breached_rules, report.total_rules, report.silent_zero_row_breaches
                ));
            }
            Ok(out)
        }
        FabricSubcommand::TenantAudit(cmd) => {
            let mut input = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<TenantGovernanceInput>(&raw)
                    .map_err(|e| format!("invalid TenantGovernanceInput JSON: {e}"))?
            } else if args.sample {
                sample_tenant_governance_input(Utc::now())
            } else {
                return Err(
                    "pass --input <json> with a TenantGovernanceInput bundle or --sample to run against synthetic Larkspur governance data".to_string(),
                );
            };
            if let Some(days) = cmd.stale_days {
                input.stale_lookback_days = days;
            }
            if let Some(days) = cmd.credential_warning_days {
                input.credential_warning_days = days;
            }
            let report = audit_tenant_governance(&input);
            Ok(match args.format {
                OutputFormat::Markdown => report.to_markdown(),
                OutputFormat::Csv => report.to_csv(),
                _ => report.to_json(),
            })
        }
        FabricSubcommand::GitOps(cmd) => {
            let req = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<GitOperationRequest>(&raw)
                    .map_err(|e| format!("invalid GitOperationRequest JSON: {e}"))?
            } else {
                let workspace_id = match (&cmd.workspace, args.sample) {
                    (Some(ws), _) => ws.clone(),
                    (None, true) => "ws-sales-dev".to_string(),
                    (None, false) => {
                        return Err(
                            "pass --workspace <id>, --input <json>, or --sample for git-ops"
                                .to_string(),
                        );
                    }
                };
                let kind = match cmd.op {
                    GitOpKindArg::Commit => GitOperationKind::CommitToGit,
                    GitOpKindArg::Update => GitOperationKind::UpdateFromGit,
                };
                let items: Vec<GitItemRef> = if !cmd.items.is_empty() {
                    cmd.items
                        .iter()
                        .map(|id| GitItemRef {
                            logical_id: None,
                            object_id: id.clone(),
                            display_name: id.clone(),
                            item_type: "Item".to_string(),
                        })
                        .collect()
                } else if args.sample && kind == GitOperationKind::CommitToGit {
                    vec![GitItemRef {
                        logical_id: Some("logical-nb-orders".into()),
                        object_id: "nb-orders-dev".into(),
                        display_name: "Transform Orders".into(),
                        item_type: "Notebook".into(),
                    }]
                } else {
                    Vec::new()
                };
                GitOperationRequest {
                    workspace_id,
                    kind,
                    conflict_policy: cmd.conflict_policy.into(),
                    commit_message: cmd.message.clone().or_else(|| {
                        if args.sample && kind == GitOperationKind::CommitToGit {
                            Some("Sync Larkspur dev notebook changes".into())
                        } else {
                            None
                        }
                    }),
                    workspace_head: cmd.workspace_head.clone().or_else(|| {
                        if args.sample {
                            Some("a1b2c3d4e5f6".into())
                        } else {
                            None
                        }
                    }),
                    remote_commit_hash: cmd.remote_commit.clone().or_else(|| {
                        if args.sample && kind == GitOperationKind::UpdateFromGit {
                            Some("f6e5d4c3b2a1".into())
                        } else {
                            None
                        }
                    }),
                    items,
                }
            };
            let plan = plan_git_operation(&req);
            Ok(match args.format {
                OutputFormat::Markdown => format_git_plan_markdown(&plan),
                OutputFormat::Csv => format_git_plan_csv(&plan),
                _ => serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".into()),
            })
        }
        FabricSubcommand::DeployPlan(cmd) => {
            let req = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<DeploymentPlanRequest>(&raw)
                    .map_err(|e| format!("invalid DeploymentPlanRequest JSON: {e}"))?
            } else if args.sample
                || (cmd.pipeline_id.is_some()
                    && cmd.source_stage_id.is_some()
                    && cmd.target_stage_id.is_some())
            {
                let smoke_test_tables = if cmd.smoke_tables.is_empty() && args.sample {
                    vec!["dbo.orders".into(), "dbo.customers".into()]
                } else {
                    cmd.smoke_tables.clone()
                };
                DeploymentPlanRequest {
                    pipeline_id: cmd
                        .pipeline_id
                        .clone()
                        .unwrap_or_else(|| "dp-sales-analytics".into()),
                    pipeline_name: cmd
                        .pipeline_name
                        .clone()
                        .unwrap_or_else(|| "Sales Analytics Release".into()),
                    source_stage_id: cmd
                        .source_stage_id
                        .clone()
                        .unwrap_or_else(|| "stage-test".into()),
                    source_stage_name: cmd
                        .source_stage_name
                        .clone()
                        .unwrap_or_else(|| "Test".into()),
                    target_stage_id: cmd
                        .target_stage_id
                        .clone()
                        .unwrap_or_else(|| "stage-prod".into()),
                    target_stage_name: cmd
                        .target_stage_name
                        .clone()
                        .unwrap_or_else(|| "Production".into()),
                    items: vec![
                        SelectiveDeployItem {
                            source_item_id: "nb-orders-test".into(),
                            item_type: "Notebook".into(),
                            display_name: "Transform Orders".into(),
                        },
                        SelectiveDeployItem {
                            source_item_id: "sm-sales-test".into(),
                            item_type: "SemanticModel".into(),
                            display_name: "Sales Executive Model".into(),
                        },
                    ],
                    note: cmd.note.clone(),
                    allow_create_item: true,
                    allow_overwrite_item: true,
                    preflight_blockers: Vec::new(),
                    smoke_test_tables,
                }
            } else {
                return Err(
                    "pass --input <json>, --pipeline-id/--source-stage-id/--target-stage-id, or --sample for deploy-plan".to_string(),
                );
            };
            let plan = plan_selective_deployment(&req);
            Ok(match args.format {
                OutputFormat::Markdown => format_deploy_plan_markdown(&plan),
                OutputFormat::Csv => format_deploy_plan_csv(&plan),
                _ => serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".into()),
            })
        }
        FabricSubcommand::ScheduleApply(cmd) => {
            let targets: Vec<ScheduleApplyTarget> = if let Some(path) = &cmd.input {
                let raw = std::fs::read_to_string(path)
                    .map_err(|e| format!("failed reading {}: {e}", path.display()))?;
                serde_json::from_str::<Vec<ScheduleApplyTarget>>(&raw)
                    .map_err(|e| format!("invalid ScheduleApplyTarget JSON array: {e}"))?
            } else if args.sample {
                let stagger = sample_stagger_plan();
                stagger
                    .proposals
                    .into_iter()
                    .enumerate()
                    .map(|(idx, proposal)| ScheduleApplyTarget {
                        workspace_id: proposal.workspace.clone(),
                        item_id: format!("item-{:03}", idx + 1),
                        job_type: proposal.item_type.clone(),
                        schedule_id: format!("sched-{:03}", idx + 1),
                        enabled: true,
                        start_date_time: "2026-01-01T00:00:00".into(),
                        end_date_time: "2027-01-01T00:00:00".into(),
                        local_time_zone_id: cmd.time_zone.clone(),
                        proposal,
                    })
                    .collect()
            } else {
                return Err(
                    "pass --input <json> with a ScheduleApplyTarget array or --sample to plan from the sample stagger report".to_string(),
                );
            };
            let plan = plan_schedule_apply(&targets);
            Ok(match args.format {
                OutputFormat::Markdown => format_schedule_apply_markdown(&plan),
                OutputFormat::Csv => format_schedule_apply_csv(&plan),
                _ => serde_json::to_string_pretty(&plan).unwrap_or_else(|_| "{}".into()),
            })
        }
    }
}

async fn build_sample_maintenance_plan(
    now: chrono::DateTime<Utc>,
    retention_hours: u32,
) -> sqlly_fabric::maintenance_planner::MaintenancePlan {
    let gold_key = ResourceKey {
        workspace_id: "ws-sales-prod".into(),
        item_id: "lh-gold".into(),
    };
    let silver_key = ResourceKey {
        workspace_id: "ws-sales-prod".into(),
        item_id: "lh-silver".into(),
    };
    let bronze_key = ResourceKey {
        workspace_id: "ws-sales-prod".into(),
        item_id: "lh-bronze".into(),
    };
    let stores = sample_lakehouse_logs(
        now,
        gold_key.clone(),
        silver_key.clone(),
        bronze_key.clone(),
    );
    let lakehouse_names = [
        (&gold_key, "Sales Prod", "Gold_Lakehouse"),
        (&silver_key, "Sales Prod", "Silver_Lakehouse"),
        (&bronze_key, "Sales Prod", "Bronze_Lakehouse"),
    ];
    let mut inputs = Vec::new();
    for (key, store) in stores {
        let (ws_name, lh_name) = lakehouse_names
            .iter()
            .find(|(k, _, _)| **k == key)
            .map(|(_, w, l)| (*w, *l))
            .unwrap_or(("Sample Workspace", "Lakehouse"));
        if let Ok(lh) = sqlly_fabric::table_health::read_lakehouse(
            &store,
            key,
            &LogLimits::default(),
            4,
            now,
            FactSource::SampleData,
            |_, _| {},
        )
        .await
        {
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
    }
    build_maintenance_plan(&inputs, retention_hours)
}

fn build_demo_local_git_items(live: &[LiveGitItem]) -> Vec<LocalGitItem> {
    let mut local = Vec::new();
    for (idx, item) in live.iter().enumerate() {
        // Leave the last live item absent from Git to demonstrate a `LiveOnly` diff entry.
        if live.len() > 1 && idx + 1 == live.len() {
            continue;
        }
        let mut parts: Vec<LocalGitPart> = item
            .definition
            .parts
            .iter()
            .map(|p| LocalGitPart {
                path: p.path.clone(),
                kind: p.kind,
                bytes: p.bytes.clone(),
                sha256: p.sha256.clone(),
                text: p.text.clone(),
            })
            .collect();
        // Modify the first text part of the first item to demonstrate a `Modified` diff entry.
        if idx == 0
            && let Some(first_part) = parts.first_mut()
            && let Some(ref mut text) = first_part.text
        {
            text.push_str("\n# local Git branch edit\n");
            first_part.bytes = text.as_bytes().to_vec();
            first_part.sha256 = "demo-modified-sha256".into();
        }
        local.push(LocalGitItem {
            logical_id: Some(item.key.item_id.clone()),
            display_name: item.display_name.clone(),
            item_type: item.item_type.clone(),
            relative_dir: format!("{}.{}", item.display_name, item.item_type.api_name()),
            parts,
        });
    }
    // Add one local-only item to demonstrate a `GitOnly` diff entry.
    let demo_py = "# Pending promotion from feature branch\nprint('hello fabric')\n";
    local.push(LocalGitItem {
        logical_id: Some("git-only-demo-notebook".into()),
        display_name: "NB_Feature_Draft".into(),
        item_type: ItemType::Notebook,
        relative_dir: "NB_Feature_Draft.Notebook".into(),
        parts: vec![LocalGitPart {
            path: "notebook-content.py".into(),
            kind: PartKind::Python,
            bytes: demo_py.as_bytes().to_vec(),
            sha256: "demo-git-only-sha256".into(),
            text: Some(demo_py.into()),
        }],
    });
    local
}

fn snapshot_from_inventory(
    inv: &Inventory,
    tenant_label: &str,
    now: chrono::DateTime<Utc>,
) -> TenantBaselineSnapshot {
    TenantBaselineSnapshot {
        schema_version: TENANT_BASELINE_SCHEMA_VERSION,
        captured_at: now.to_rfc3339(),
        tenant_label: tenant_label.to_string(),
        workspaces: inv
            .workspaces
            .iter()
            .map(|w| BaselineWorkspace {
                id: w.id.clone(),
                name: w.display_name.clone(),
                capacity_id: w.capacity_id.clone(),
                stage: None,
            })
            .collect(),
        items: inv
            .items
            .iter()
            .map(|i| BaselineItem {
                workspace_id: i.key.workspace_id.clone(),
                item_id: i.key.item_id.clone(),
                display_name: i.display_name.clone(),
                item_type: i.item_type.api_name().to_string(),
                definition_hash: None,
            })
            .collect(),
        shortcuts: Vec::new(),
        dev_refs_in_prod: Vec::new(),
        direct_lake_over_guardrails: Vec::new(),
        schema_drift_tables: Vec::new(),
    }
}

fn read_snapshot_file(path: &std::path::Path) -> Result<TenantBaselineSnapshot, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read snapshot {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| {
        format!(
            "invalid TenantBaselineSnapshot JSON in {}: {e}",
            path.display()
        )
    })
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct OneLakeFilesInput {
    pub workspace: String,
    pub lakehouse: String,
    pub entries: Vec<OneLakeFileEntry>,
    #[serde(default)]
    pub shortcuts: Vec<OneLakeShortcutCheck>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct FreshnessSlaInput {
    #[serde(default)]
    pub now_utc: Option<DateTime<Utc>>,
    pub rules: Vec<FreshnessSlaRule>,
    pub observations: Vec<TableCommitObservation>,
    #[serde(default)]
    pub fallback_events: Vec<DirectLakeFallbackEvent>,
}

pub(crate) fn parse_capacity_sku(raw: &str) -> Result<CapacitySku, String> {
    match raw.trim().to_ascii_uppercase().as_str() {
        "F2" => Ok(CapacitySku::F2),
        "F4" => Ok(CapacitySku::F4),
        "F8" => Ok(CapacitySku::F8),
        "F16" => Ok(CapacitySku::F16),
        "F32" => Ok(CapacitySku::F32),
        "F64" => Ok(CapacitySku::F64),
        "F128" => Ok(CapacitySku::F128),
        "F256" => Ok(CapacitySku::F256),
        "F512" => Ok(CapacitySku::F512),
        "F1024" => Ok(CapacitySku::F1024),
        "F2048" => Ok(CapacitySku::F2048),
        other => Err(format!(
            "unknown Fabric capacity SKU `{other}`; expected F2, F4, F8, F16, F32, F64, F128, F256, F512, F1024, or F2048"
        )),
    }
}

pub(crate) fn sample_capacity_metrics_input(now: DateTime<Utc>) -> CapacityMetricsInput {
    CapacityMetricsInput {
        capacity_name: "larkspur-prod-f64".into(),
        current_sku: CapacitySku::F64,
        samples: vec![
            CapacityWindowSample {
                timestamp: now - Duration::minutes(45),
                interactive_cu_pct: 28.0,
                background_cu_pct: 34.0,
                smoothing_cu_pct: 8.0,
                burst_cu_pct: 0.0,
                throttled_ops: 0,
                rejected_ops: 0,
            },
            CapacityWindowSample {
                timestamp: now - Duration::minutes(30),
                interactive_cu_pct: 42.0,
                background_cu_pct: 48.0,
                smoothing_cu_pct: 16.0,
                burst_cu_pct: 12.0,
                throttled_ops: 14,
                rejected_ops: 0,
            },
            CapacityWindowSample {
                timestamp: now - Duration::minutes(15),
                interactive_cu_pct: 31.0,
                background_cu_pct: 36.0,
                smoothing_cu_pct: 9.0,
                burst_cu_pct: 0.0,
                throttled_ops: 0,
                rejected_ops: 0,
            },
        ],
        item_usage: vec![
            ItemCuUsage {
                workspace_id: "ws-sales-prod".into(),
                workspace_name: "Sales Analytics (Prod)".into(),
                domain: Some("Commercial".into()),
                item_id: "sm-sales-exec".into(),
                item_name: "Sales Executive Model".into(),
                item_type: "SemanticModel".into(),
                user_principal: "bi-service@larkspur.example".into(),
                interactive_cu_sec: 18_400.0,
                background_cu_sec: 11_200.0,
                storage_gb: 420.0,
            },
            ItemCuUsage {
                workspace_id: "ws-sales-prod".into(),
                workspace_name: "Sales Analytics (Prod)".into(),
                domain: Some("Commercial".into()),
                item_id: "nb-orders-etl".into(),
                item_name: "Transform Orders".into(),
                item_type: "Notebook".into(),
                user_principal: "etl-runner@larkspur.example".into(),
                interactive_cu_sec: 1_200.0,
                background_cu_sec: 24_600.0,
                storage_gb: 1_150.0,
            },
            ItemCuUsage {
                workspace_id: "ws-finance-prod".into(),
                workspace_name: "Finance Reporting (Prod)".into(),
                domain: Some("Finance".into()),
                item_id: "wh-finance".into(),
                item_name: "Finance Warehouse".into(),
                item_type: "Warehouse".into(),
                user_principal: "finance-ops@larkspur.example".into(),
                interactive_cu_sec: 9_800.0,
                background_cu_sec: 6_400.0,
                storage_gb: 680.0,
            },
        ],
        price: Some(sqlly_fabric::capacity::sample::price()),
        reserved_per_cu_hour: sqlly_fabric::capacity::sample::reservation_terms()
            .first()
            .map(|t| t.per_cu_hour()),
        storage_per_gb_month: Some(0.024),
        active_hours_per_day: Some(16.0),
    }
}

pub(crate) fn sample_onelake_files_input(now: DateTime<Utc>) -> OneLakeFilesInput {
    OneLakeFilesInput {
        workspace: "Sales Analytics (Prod)".into(),
        lakehouse: "lh_bronze".into(),
        entries: vec![
            OneLakeFileEntry {
                path: "Files/raw/orders".into(),
                is_dir: true,
                size_bytes: 0,
                last_modified: Some(now - Duration::hours(2)),
                content_type: None,
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "Files/raw/orders/2026-12-20.parquet".into(),
                is_dir: false,
                size_bytes: 48_200_000,
                last_modified: Some(now - Duration::hours(1)),
                content_type: Some("application/octet-stream".into()),
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "Files/landing/events/clickstream.jsonl".into(),
                is_dir: false,
                size_bytes: 12_400_000,
                last_modified: Some(now - Duration::minutes(30)),
                content_type: Some("application/x-ndjson".into()),
                shortcut_target: None,
            },
            OneLakeFileEntry {
                path: "Files/exports/daily_summary.csv".into(),
                is_dir: false,
                size_bytes: 2_150_000,
                last_modified: Some(now - Duration::hours(3)),
                content_type: Some("text/csv".into()),
                shortcut_target: None,
            },
        ],
        shortcuts: vec![
            OneLakeShortcutCheck {
                name: "erp_invoices".into(),
                path: "Files/shortcuts/erp_invoices".into(),
                target_type: ShortcutTargetType::Adls,
                target_uri: "abfss://erp@larkspurprod.dfs.core.windows.net/invoices".into(),
                status: ShortcutHealthStatus::Healthy,
                detail: "Verified reachable via managed identity.".into(),
            },
            OneLakeShortcutCheck {
                name: "staging_customers".into(),
                path: "Files/shortcuts/staging_customers".into(),
                target_type: ShortcutTargetType::OneLake,
                target_uri: "abfss://ws-sales-dev@onelake.dfs.fabric.microsoft.com/lh_bronze.Lakehouse/Files/customers".into(),
                status: ShortcutHealthStatus::CrossEnvLeak,
                detail: "Production Lakehouse shortcut points to a Development workspace.".into(),
            },
        ],
    }
}

pub(crate) fn sample_freshness_sla_input(now: DateTime<Utc>) -> FreshnessSlaInput {
    FreshnessSlaInput {
        now_utc: Some(now),
        rules: vec![
            FreshnessSlaRule {
                workspace: "Sales Analytics (Prod)".into(),
                lakehouse: "lh_gold".into(),
                table: "dbo.orders".into(),
                max_staleness_hours: 4.0,
                require_non_zero_rows: true,
            },
            FreshnessSlaRule {
                workspace: "Sales Analytics (Prod)".into(),
                lakehouse: "lh_gold".into(),
                table: "dbo.inventory_snapshots".into(),
                max_staleness_hours: 6.0,
                require_non_zero_rows: true,
            },
            FreshnessSlaRule {
                workspace: "Sales Analytics (Prod)".into(),
                lakehouse: "lh_silver".into(),
                table: "dbo.web_events".into(),
                max_staleness_hours: 2.0,
                require_non_zero_rows: true,
            },
        ],
        observations: vec![
            TableCommitObservation {
                workspace: "Sales Analytics (Prod)".into(),
                lakehouse: "lh_gold".into(),
                table: "dbo.orders".into(),
                last_commit_utc: now - Duration::minutes(45),
                last_operation: "MERGE".into(),
                rows_added: 14_250,
                last_pipeline_status: Some("Completed".into()),
            },
            TableCommitObservation {
                workspace: "Sales Analytics (Prod)".into(),
                lakehouse: "lh_gold".into(),
                table: "dbo.inventory_snapshots".into(),
                last_commit_utc: now - Duration::hours(9),
                last_operation: "WRITE".into(),
                rows_added: 8_100,
                last_pipeline_status: Some("Completed".into()),
            },
            TableCommitObservation {
                workspace: "Sales Analytics (Prod)".into(),
                lakehouse: "lh_silver".into(),
                table: "dbo.web_events".into(),
                last_commit_utc: now - Duration::minutes(20),
                last_operation: "APPEND".into(),
                rows_added: 0,
                last_pipeline_status: Some("Completed".into()),
            },
        ],
        fallback_events: vec![DirectLakeFallbackEvent {
            model_name: "Sales Executive Model".into(),
            table_name: "dbo.orders".into(),
            timestamp_utc: now - Duration::minutes(15),
            reason: "SQL Analytics Endpoint view referenced by Direct Lake partition".into(),
            query_duration_ms: 4_820,
            user_principal: "cfo@larkspur.example".into(),
        }],
    }
}

pub(crate) fn sample_tenant_governance_input(now: DateTime<Utc>) -> TenantGovernanceInput {
    TenantGovernanceInput {
        evaluated_at_utc: now,
        stale_lookback_days: 30,
        credential_warning_days: 30,
        tenant_settings: vec![
            TenantSettingEntry {
                setting_name: "PublishToWeb".into(),
                enabled: true,
                security_groups: Vec::new(),
                enabled_for_entire_org: true,
            },
            TenantSettingEntry {
                setting_name: "ExportData".into(),
                enabled: true,
                security_groups: vec!["sg-fabric-analysts".into()],
                enabled_for_entire_org: false,
            },
        ],
        assets: vec![
            WorkspaceAsset {
                workspace_id: "ws-sales-prod".into(),
                workspace_name: "Sales Analytics (Prod)".into(),
                item_id: "sm-sales-exec".into(),
                item_name: "Sales Executive Model".into(),
                item_type: "SemanticModel".into(),
                domain: Some("Commercial".into()),
                sensitivity_label: Some("Confidential".into()),
                endorsement: Some("Certified".into()),
                active_admins: vec!["alice@larkspur.example".into()],
            },
            WorkspaceAsset {
                workspace_id: "ws-legacy-adhoc".into(),
                workspace_name: "Legacy Ad-Hoc".into(),
                item_id: "rpt-old-q1".into(),
                item_name: "FY24 Q1 Revenue".into(),
                item_type: "Report".into(),
                domain: None,
                sensitivity_label: None,
                endorsement: None,
                active_admins: Vec::new(),
            },
        ],
        activity: vec![
            ActivityEventSummary {
                workspace_id: "ws-sales-prod".into(),
                item_id: "sm-sales-exec".into(),
                last_viewed_utc: Some(now - Duration::days(1)),
                view_count_in_window: 312,
            },
            ActivityEventSummary {
                workspace_id: "ws-legacy-adhoc".into(),
                item_id: "rpt-old-q1".into(),
                last_viewed_utc: Some(now - Duration::days(75)),
                view_count_in_window: 0,
            },
        ],
        credentials: vec![CredentialExpiryRecord {
            app_name: "spn-fabric-ci-deployer".into(),
            app_id: "11111111-2222-3333-4444-555555555555".into(),
            kind: CredentialKind::Secret,
            expires_utc: now + Duration::days(12),
            used_by_connections: vec!["sql-erp-prod".into()],
        }],
        gateways: vec![GatewayHealthRecord {
            gateway_name: "gw-onprem-erp-01".into(),
            status: "Online".into(),
            version: "3000.214.5".into(),
            out_of_date: true,
            failed_datasources: vec!["erp_gl_readonly".into()],
        }],
        bcdr_records: vec![BcdrPostureRecord {
            workspace: "Sales Analytics (Prod)".into(),
            has_restore_points: true,
            bcdr_enabled: false,
            cross_region_backup: false,
        }],
    }
}

fn csv_field(raw: &str) -> String {
    if raw.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", raw.replace('"', "\"\""))
    } else {
        raw.to_string()
    }
}

fn parse_refresh_table(raw: &str) -> SqlEndpointTableRef {
    if let Some((schema, name)) = raw.split_once('.') {
        SqlEndpointTableRef {
            schema: schema.trim().to_string(),
            name: name.trim().to_string(),
        }
    } else {
        SqlEndpointTableRef {
            schema: "dbo".to_string(),
            name: raw.trim().to_string(),
        }
    }
}

fn build_run_ops_request(cmd: &RunOpsCmd, sample: bool) -> Result<RunOperationRequest, String> {
    let action = match (cmd.action, sample) {
        (Some(a), _) => a,
        (None, true) => RunOpsActionArg::TriggerPipeline,
        (None, false) => {
            return Err(
                "pass --input <json>, --stderr-file <path>, --action <trigger-pipeline|trigger-notebook|refresh-model|cancel|retry|metadata-sync>, or --sample".to_string(),
            );
        }
    };
    let workspace_id = match (&cmd.workspace, sample) {
        (Some(ws), _) => ws.clone(),
        (None, true) => "ws-sales-prod".to_string(),
        (None, false) => {
            return Err("missing --workspace <id> (or pass --sample)".to_string());
        }
    };
    let item_id = match (&cmd.item, sample) {
        (Some(id), _) => id.clone(),
        (None, true) => match action {
            RunOpsActionArg::TriggerPipeline => "pl-daily-orders".to_string(),
            RunOpsActionArg::TriggerNotebook => "nb-orders-etl".to_string(),
            RunOpsActionArg::RefreshModel => "sm-sales-exec".to_string(),
            RunOpsActionArg::Cancel | RunOpsActionArg::Retry => "pl-daily-orders".to_string(),
            RunOpsActionArg::MetadataSync => "sqlep-lh-gold".to_string(),
        },
        (None, false) => {
            return Err("missing --item <id> (or pass --sample)".to_string());
        }
    };

    Ok(match action {
        RunOpsActionArg::TriggerPipeline => RunOperationRequest::TriggerPipeline {
            workspace_id,
            pipeline_id: item_id,
            parameters: BTreeMap::new(),
        },
        RunOpsActionArg::TriggerNotebook => RunOperationRequest::TriggerNotebook {
            workspace_id,
            notebook_id: item_id,
            parameters: BTreeMap::new(),
        },
        RunOpsActionArg::RefreshModel => RunOperationRequest::RefreshSemanticModel {
            workspace_id,
            model_id: item_id,
            refresh_type: cmd.refresh_type.clone(),
            commit_mode: None,
            tables: cmd.tables.clone(),
        },
        RunOpsActionArg::Cancel => {
            let job_instance_id = match (&cmd.job_instance_id, sample) {
                (Some(j), _) => j.clone(),
                (None, true) => "job-991042".to_string(),
                (None, false) => {
                    return Err("missing --job-instance-id <id> for --action cancel".to_string());
                }
            };
            RunOperationRequest::CancelJob {
                workspace_id,
                item_id,
                job_instance_id,
            }
        }
        RunOpsActionArg::Retry => RunOperationRequest::RetryJob {
            workspace_id,
            item_id,
            job_type: cmd.job_type.clone(),
            execution_data: None,
        },
        RunOpsActionArg::MetadataSync => RunOperationRequest::RefreshSqlEndpointMetadata {
            workspace_id,
            sql_endpoint_id: item_id,
            tables: cmd.tables.iter().map(|t| parse_refresh_table(t)).collect(),
        },
    })
}

fn format_run_plan_markdown(plan: &sqlly_fabric::run_ops::RunOperationPlan) -> String {
    let mut out = format!(
        "# Fabric Run Operation Plan: {}\n\n- **Method:** `{}`\n- **URL:** `{}`\n- **Safety level:** {}\n- **Summary:** {}\n",
        plan.operation,
        plan.method,
        plan.url,
        plan.safety_level.label(),
        plan.dry_run_summary,
    );
    if !plan.warnings.is_empty() {
        out.push_str("\n## Warnings\n");
        for w in &plan.warnings {
            out.push_str(&format!("- {w}\n"));
        }
    }
    if let Some(body) = &plan.body {
        let pretty = serde_json::to_string_pretty(body).unwrap_or_else(|_| "{}".into());
        out.push_str(&format!("\n## Request Payload\n```json\n{pretty}\n```\n"));
    }
    out
}

fn format_run_plan_csv(plan: &sqlly_fabric::run_ops::RunOperationPlan) -> String {
    format!(
        "operation,method,url,safety_level,dry_run_summary\n{},{},{},{},{}\n",
        csv_field(&plan.operation),
        csv_field(&plan.method),
        csv_field(&plan.url),
        csv_field(plan.safety_level.label()),
        csv_field(&plan.dry_run_summary),
    )
}

fn format_spark_diagnosis_markdown(diag: &sqlly_fabric::run_ops::SparkFailureDiagnosis) -> String {
    let mut out = format!(
        "# Spark / Livy Failure Triage\n\n- **Category:** {}\n- **Confidence:** {:?}\n- **Summary:** {}\n",
        diag.category.label(),
        diag.confidence,
        diag.summary,
    );
    if !diag.matched_lines.is_empty() {
        out.push_str("\n## Matched Lines\n");
        for line in &diag.matched_lines {
            out.push_str(&format!("- `{line}`\n"));
        }
    }
    if !diag.remediation_steps.is_empty() {
        out.push_str("\n## Remediation Steps\n");
        for step in &diag.remediation_steps {
            out.push_str(&format!("- {step}\n"));
        }
    }
    out
}

fn format_spark_diagnosis_csv(diag: &sqlly_fabric::run_ops::SparkFailureDiagnosis) -> String {
    format!(
        "category,confidence,summary,remediation_steps\n{},{:?},{},{}\n",
        csv_field(diag.category.label()),
        diag.confidence,
        csv_field(&diag.summary),
        csv_field(&diag.remediation_steps.join(" | ")),
    )
}

fn format_git_plan_markdown(plan: &sqlly_fabric::git_ops::GitOperationPlan) -> String {
    let pretty = serde_json::to_string_pretty(&plan.payload).unwrap_or_else(|_| "{}".into());
    format!(
        "# Fabric Git Operation Plan ({:?})\n\n- **Method:** `{}`\n- **URL:** `{}`\n- **Conflict policy:** `{}`\n- **Item count:** {}\n- **Dry-run preview:** {}\n\n## Request Payload\n```json\n{pretty}\n```\n",
        plan.kind,
        plan.method,
        plan.url,
        plan.conflict_policy.api_value(),
        plan.item_count,
        plan.dry_run_preview,
    )
}

fn format_git_plan_csv(plan: &sqlly_fabric::git_ops::GitOperationPlan) -> String {
    format!(
        "kind,method,url,conflict_policy,item_count,dry_run_preview\n{:?},{},{},{},{},{}\n",
        plan.kind,
        csv_field(&plan.method),
        csv_field(&plan.url),
        csv_field(plan.conflict_policy.api_value()),
        plan.item_count,
        csv_field(&plan.dry_run_preview),
    )
}

fn format_deploy_plan_markdown(plan: &sqlly_fabric::git_ops::DeploymentPlan) -> String {
    let pretty = serde_json::to_string_pretty(&plan.payload).unwrap_or_else(|_| "{}".into());
    let mut out = format!(
        "# Deployment Pipeline Promotion Plan: {}\n\n- **Stages:** {} -> {}\n- **Method:** `{}`\n- **URL:** `{}`\n- **Blocked:** {}\n- **Note:** {}\n- **Dry-run preview:** {}\n",
        plan.pipeline_name,
        plan.from_stage,
        plan.to_stage,
        plan.method,
        plan.url,
        plan.blocked,
        plan.note,
        plan.dry_run_preview,
    );
    if !plan.blockers.is_empty() {
        out.push_str("\n## Preflight Blockers\n");
        for b in &plan.blockers {
            out.push_str(&format!("- {b}\n"));
        }
    }
    if !plan.smoke_test_queries.is_empty() {
        out.push_str("\n## Post-Deploy Smoke Test SQL\n```sql\n");
        for q in &plan.smoke_test_queries {
            out.push_str(q);
            out.push('\n');
        }
        out.push_str("```\n");
    }
    out.push_str(&format!("\n## Request Payload\n```json\n{pretty}\n```\n"));
    out
}

fn format_deploy_plan_csv(plan: &sqlly_fabric::git_ops::DeploymentPlan) -> String {
    format!(
        "pipeline_id,pipeline_name,from_stage,to_stage,method,url,blocked,blockers,smoke_test_count\n{},{},{},{},{},{},{},{},{}\n",
        csv_field(&plan.pipeline_id),
        csv_field(&plan.pipeline_name),
        csv_field(&plan.from_stage),
        csv_field(&plan.to_stage),
        csv_field(&plan.method),
        csv_field(&plan.url),
        plan.blocked,
        csv_field(&plan.blockers.join(" | ")),
        plan.smoke_test_queries.len(),
    )
}

fn format_schedule_apply_markdown(plan: &sqlly_fabric::git_ops::ScheduleApplyPlan) -> String {
    let mut out = format!(
        "# Fabric Schedule Apply Plan\n\n- **Patches:** {}\n- **Skipped (pinned/unchanged):** {}\n- **Summary:** {}\n",
        plan.patches.len(),
        plan.skipped_pinned_or_unchanged,
        plan.dry_run_preview,
    );
    if !plan.patches.is_empty() {
        out.push_str(
            "\n| Item | Job Type | Offset (min) | Before Cron | After Cron | Endpoint |\n|---|---|---:|---|---|---|\n",
        );
        for p in &plan.patches {
            out.push_str(&format!(
                "| {} | {} | {} | `{}` | `{}` | `{} {}` |\n",
                p.item_name,
                p.job_type,
                p.offset_minutes,
                p.before_cron,
                p.after_cron,
                p.method,
                p.url
            ));
        }
    }
    out
}

fn format_schedule_apply_csv(plan: &sqlly_fabric::git_ops::ScheduleApplyPlan) -> String {
    let mut out = String::from(
        "workspace_id,item_id,item_name,job_type,schedule_id,offset_minutes,before_cron,after_cron,method,url\n",
    );
    for p in &plan.patches {
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{}\n",
            csv_field(&p.workspace_id),
            csv_field(&p.item_id),
            csv_field(&p.item_name),
            csv_field(&p.job_type),
            csv_field(&p.schedule_id),
            p.offset_minutes,
            csv_field(&p.before_cron),
            csv_field(&p.after_cron),
            csv_field(&p.method),
            csv_field(&p.url),
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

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
            .block_on(ReqwestTransport::new().unwrap().send(&request, "tok"))
            .unwrap();
        assert_eq!((reply.status, reply.body.as_str()), (202, ""));
        assert_eq!(reply.header("location"), Some("https://x/instances/r1"));
        assert!(served.join().unwrap().contains("content-length: "));
    }

    #[derive(Parser, Debug)]
    struct TestCli {
        #[command(flatten)]
        fabric: FabricArgs,
    }

    fn run_cli(argv: &[&str]) -> Result<String, String> {
        let mut full = vec!["fabric"];
        full.extend_from_slice(argv);
        let parsed = TestCli::try_parse_from(full).map_err(|e| e.to_string())?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let local = tokio::task::LocalSet::new();
        rt.block_on(local.run_until(run_async(parsed.fabric, |name, _| {
            Err(format!("no connection named {name}"))
        })))
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed() {
        use std::io::{Read, Write};
        let _ = rustls::crypto::ring::default_provider().install_default();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1/deploy", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            // The second answer is what a followed redirect would report.
            for answer in [
                "HTTP/1.1 302 Found\r\nLocation: /elsewhere\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ] {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                let _ = stream.read(&mut [0; 4096]);
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        let request = HttpRequest {
            method: Method::Post,
            url,
            body: None,
            max_body_bytes: 1024,
        };
        let reply = FabricTransport::send(&ReqwestTransport::new().unwrap(), &request, "tok")
            .await
            .unwrap();
        assert_eq!(reply.status, 302);
    }

    #[test]
    fn duckdb_query_sample_and_files() {
        let out = run_cli(&[
            "duckdb-query",
            "--sample",
            "--limit",
            "25",
            "--credential-chain",
        ])
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert!(v["abfss_uri"].as_str().unwrap().contains("Tables/orders"));
        assert!(v["sql"].as_str().unwrap().contains("LIMIT 25"));

        let files_md = run_cli(&[
            "duckdb-query",
            "--workspace",
            "ws-1",
            "--lakehouse",
            "lh-1",
            "--files",
            "raw/orders.parquet",
            "--file-format",
            "parquet",
            "--format",
            "markdown",
        ])
        .unwrap();
        assert!(files_md.contains("abfss://"));
        assert!(files_md.contains("raw/orders.parquet"));
    }

    #[test]
    fn lint_inline_file_and_fail_on_error() {
        let sample_out = run_cli(&["lint", "--sample"]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&sample_out).unwrap();
        assert!(v["errorCount"].as_u64().unwrap() >= 1);

        let err = run_cli(&[
            "lint",
            "--sql",
            "CREATE TRIGGER dbo.t ON dbo.orders AFTER INSERT AS BEGIN SELECT 1; END;",
            "--mode",
            "warehouse",
            "--fail-on-error",
        ])
        .unwrap_err();
        assert!(err.contains("error"));

        let ok = run_cli(&[
            "lint",
            "--sql",
            "SELECT order_id FROM dbo.orders;",
            "--mode",
            "sql-endpoint",
            "--fail-on-error",
            "--format",
            "markdown",
        ])
        .unwrap();
        assert!(ok.contains("sql-endpoint"));

        let dir = tempfile::tempdir().unwrap();
        let sql_path = dir.path().join("q.sql");
        std::fs::write(&sql_path, "SELECT 1;\n").unwrap();
        let file_out = run_cli(&[
            "lint",
            "--file",
            sql_path.to_str().unwrap(),
            "--format",
            "csv",
        ])
        .unwrap();
        assert!(file_out.starts_with("severity,code,line,column,message,suggestion"));
    }

    #[test]
    fn kql_ops_and_vertipaq() {
        let kql_json = run_cli(&["kql-ops", "--sample", "--database", "TelemetryDb"]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&kql_json).unwrap();
        assert_eq!(v["database"], "TelemetryDb");
        assert!(!v["diagnosticTabs"].as_array().unwrap().is_empty());

        let kql_md = run_cli(&["kql-ops", "--sample", "--format", "markdown"]).unwrap();
        assert!(kql_md.contains("Diagnostic KQL Tabs"));

        let vp_json = run_cli(&["vertipaq", "--sample", "--workspace", "Sales Prod"]).unwrap();
        let vp: serde_json::Value = serde_json::from_str(&vp_json).unwrap();
        assert!(
            vp["xmlaEndpoint"]
                .as_str()
                .unwrap()
                .contains("Sales%20Prod")
        );
        assert!(!vp["daxDiagnosticQueries"].as_array().unwrap().is_empty());

        let dir = tempfile::tempdir().unwrap();
        let dmv_path = dir.path().join("model.json");
        std::fs::write(
            &dmv_path,
            r#"[{"DIMENSION_NAME":"Orders","ATTRIBUTE_NAME":"OrderId","DICTIONARY_SIZE":1000,"COLUMN_SIZE":5000,"CARDINALITY":100}]"#,
        )
        .unwrap();
        let dmv_out = run_cli(&[
            "vertipaq",
            "--dmv-json",
            dmv_path.to_str().unwrap(),
            "--format",
            "csv",
        ])
        .unwrap();
        assert!(dmv_out.contains("Orders"));
        assert!(run_cli(&["vertipaq"]).unwrap_err().contains("--connection"));
    }

    #[test]
    fn maintenance_plan_clustering_storage_schema_pipeline() {
        let mp_json =
            run_cli(&["maintenance-plan", "--sample", "--retention-hours", "240"]).unwrap();
        assert!(mp_json.contains("240"));

        let mp_ipynb = run_cli(&["maintenance-plan", "--sample", "--ipynb"]).unwrap();
        let nb: serde_json::Value = serde_json::from_str(&mp_ipynb).unwrap();
        assert_eq!(nb["nbformat"], 4);

        let cl = run_cli(&["clustering", "--sample", "--format", "markdown"]).unwrap();
        assert!(!cl.is_empty());

        let sc = run_cli(&["storage-cost", "--sample", "--price-per-gb", "0.05"]).unwrap();
        let sc_v: serde_json::Value = serde_json::from_str(&sc).unwrap();
        assert_eq!(sc_v["price"]["per_gb_month"], 0.05);
        assert_eq!(sc_v["price"]["currency"], "USD");
        let euro = run_cli(&[
            "storage-cost",
            "--sample",
            "--price-per-gb",
            "0.05",
            "--currency",
            "eur",
            "--format",
            "markdown",
        ])
        .unwrap();
        assert!(euro.contains("EUR") && !euro.contains('$'));
        assert!(run_cli(&["storage-cost", "--sample", "--price-per-gb=-1"]).is_err());

        let se = run_cli(&["schema-evolution", "--sample", "--format", "csv"]).unwrap();
        assert!(!se.is_empty());

        let dag_mermaid = run_cli(&["pipeline-dag", "--sample", "--format", "mermaid"]).unwrap();
        assert!(dag_mermaid.contains("flowchart") || dag_mermaid.contains("graph"));

        let dag_md = run_cli(&["pipeline-dag", "--sample", "--format", "markdown"]).unwrap();
        assert!(!dag_md.is_empty());
    }

    #[test]
    fn env_drift_var_matrix_git_diff_tmdl_framing() {
        let ed = run_cli(&["env-drift", "--sample", "--format", "markdown"]).unwrap();
        assert!(!ed.is_empty());

        let vm = run_cli(&["var-matrix", "--sample", "--format", "csv"]).unwrap();
        assert!(!vm.is_empty());

        let gd_demo = run_cli(&["git-diff", "--sample", "--format", "markdown"]).unwrap();
        assert!(!gd_demo.is_empty());

        let dir = tempfile::tempdir().unwrap();
        let gd_repo = run_cli(&[
            "git-diff",
            "--sample",
            "--repo",
            dir.path().to_str().unwrap(),
        ])
        .unwrap();
        let gd_v: serde_json::Value = serde_json::from_str(&gd_repo).unwrap();
        assert!(gd_v.is_object());

        let tmdl_m = run_cli(&["tmdl", "--sample", "--format", "mermaid"]).unwrap();
        assert!(!tmdl_m.is_empty());

        let fr = run_cli(&["framing", "--sample", "--format", "markdown"]).unwrap();
        assert!(!fr.is_empty());
    }

    #[test]
    fn column_impact_bpa_effective_access_stagger() {
        let ci_default = run_cli(&["column-impact", "--sample"]).unwrap();
        let v: serde_json::Value = serde_json::from_str(&ci_default).unwrap();
        assert_eq!(v["column"], "Region");
        assert_eq!(v["summary"]["breaks"], 8);
        // The copy that fills the table by name is one of them.
        assert_eq!(v["summary"]["changes"], 2);
        assert_eq!(v["summary"]["stale"], 1);
        let kinds: Vec<&str> = v["affected"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|h| h["kind"].as_str())
            .collect();
        for kind in ["view", "procedure", "model_table", "measure", "visual"] {
            assert!(kinds.contains(&kind), "{kind} in {kinds:?}");
        }

        let ci_custom = run_cli(&[
            "column-impact",
            "--sample",
            "--table",
            "Larkspur Sales [Dev] \u{203a} GoldLakehouse \u{203a} dbo.orders",
            "--column",
            "Total",
            "--format",
            "markdown",
        ])
        .unwrap();
        assert!(ci_custom.contains("Total"));
        // Markdown escapes the underscores.
        assert!(
            ci_custom.contains("vw\\_revenue\\_by\\_region"),
            "{ci_custom}"
        );

        let bpa = run_cli(&["bpa", "--sample", "--format", "csv"]).unwrap();
        assert!(!bpa.is_empty());

        let ea = run_cli(&[
            "effective-access",
            "--sample",
            "--principal",
            "alice",
            "--format",
            "json",
        ])
        .unwrap();
        assert!(!ea.is_empty());

        let st = run_cli(&["stagger", "--sample", "--format", "markdown"]).unwrap();
        assert!(!st.is_empty());
    }

    #[test]
    fn column_impact_gates_sources_and_bad_names() {
        let gate = run_cli(&["column-impact", "--sample", "--fail-on-impact"]).unwrap_err();
        assert!(gate.contains("something depends"), "{gate}");
        let gate = run_cli(&["column-impact", "--sample", "--fail-on-unknown"]).unwrap_err();
        assert!(gate.contains("missing"), "{gate}");

        // Three stages each have this table.
        let many = run_cli(&[
            "column-impact",
            "--sample",
            "--table",
            "GoldLakehouse.dbo.orders",
            "--column",
            "Region",
        ])
        .unwrap_err();
        assert!(many.contains("Larkspur Sales [Test]"), "{many}");
        let none = run_cli(&[
            "column-impact",
            "--sample",
            "--table",
            "SalesWarehouse.dbo.revenue_history",
            "--column",
            "Nope",
        ])
        .unwrap_err();
        assert!(none.contains("Day, Region, Revenue"), "{none}");

        let up = run_cli(&[
            "column-impact",
            "--sample",
            "--sources",
            "--table",
            "SalesWarehouse.dbo.vw_region_trend",
            "--column",
            "Revenue",
            "--column",
            "Region",
        ])
        .unwrap();
        let v: serde_json::Value = serde_json::from_str(&up).unwrap();
        assert_eq!(v.as_array().unwrap().len(), 2);
        assert!(up.contains("orders"));

        let csv = run_cli(&[
            "column-impact",
            "--sample",
            "--table",
            "Larkspur Sales [Dev] \u{203a} GoldLakehouse \u{203a} dbo.orders",
            "--column",
            "Region",
            "--column",
            "Total",
            "--format",
            "csv",
        ])
        .unwrap();
        assert_eq!(csv.matches("status,effect").count(), 1);
        assert!(run_cli(&["column-impact", "--sample", "--format", "slack"]).is_err());
        // Without the sample a table and a column are required.
        assert!(run_cli(&["column-impact", "--repo", "."]).is_err());
    }

    #[test]
    fn column_impact_reads_a_git_folder_with_its_extras() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
            p.to_str().unwrap().to_string()
        };
        let repo = dir.path().join("repo");
        let repo = repo.to_str().unwrap();
        assert!(run_cli(&["column-lineage", "--repo", repo]).is_err());
        write(
            "repo/Gold.Lakehouse/.platform",
            r#"{"metadata": {"type": "Lakehouse", "displayName": "Gold"}, "config": {"logicalId": "a1"}}"#,
        );
        write(
            "repo/Wh.Warehouse/.platform",
            r#"{"metadata": {"type": "Warehouse", "displayName": "Wh"}, "config": {"logicalId": "a2"}}"#,
        );
        let sql = write(
            "wh.sql",
            "CREATE VIEW dbo.v AS SELECT Region FROM Gold.dbo.orders\r\nGO\r\n",
        );
        let ask = [
            "column-impact",
            "--repo",
            repo,
            "--table",
            "orders",
            "--column",
            "Region",
        ];
        let bare = run_cli(&ask).unwrap_err();
        assert!(bare.contains("No table"), "{bare}");
        let with_sql = format!("Wh={sql}");
        let mut full = ask.to_vec();
        full.extend(["--sql", &with_sql, "--format", "markdown"]);
        let md = run_cli(&full).unwrap();
        assert!(md.contains("dbo.v"), "{md}");
        full.push("--fail-on-impact");
        assert!(run_cli(&full).is_err());

        // Half a question is refused, even for the sample.
        let half = run_cli(&["column-impact", "--sample", "--table", "orders"]).unwrap_err();
        assert!(half.contains("--table and --column"), "{half}");

        // A graph written as OpenLineage reads back in, no surer than it was.
        let events = run_cli(&[
            "column-lineage",
            "--repo",
            repo,
            "--sql",
            &with_sql,
            "--as-openlineage",
        ])
        .unwrap();
        let file = write("events.ndjson", &events);
        let again = run_cli(&["column-lineage", "--repo", repo, "--openlineage", &file]).unwrap();
        assert!(again.contains("\"evidence\": \"parsed\""), "{again}");
        assert!(!again.contains("observed"), "{again}");
        let none = write("none.ndjson", "not json");
        let bad = run_cli(&["column-lineage", "--repo", repo, "--openlineage", &none]).unwrap_err();
        assert!(bad.contains("no OpenLineage events"), "{bad}");
        for format in ["csv", "markdown", "mermaid"] {
            assert!(
                !run_cli(&["column-lineage", "--sample", "--format", format])
                    .unwrap()
                    .is_empty()
            );
        }
        let bad = run_cli(&["column-lineage", "--repo", repo, "--map", "nope"]).unwrap_err();
        assert!(bad.contains("ID=Item name"), "{bad}");
    }

    /// The same code twice: with a column that no rule masks, every value in it
    /// is quoted somewhere. With a masked one, none is. Without the first half
    /// the second would also hold for code that is never quoted.
    #[test]
    fn values_quoted_for_an_open_column_are_gone_for_a_masked_one() {
        const VALUES: [&str; 6] = [
            "Direct-7001",
            "Case-7002",
            "7003001",
            "Dynamic-7004",
            "List-7005",
            "Next-7006",
        ];
        let answers = |column: &str| {
            let dir = tempfile::tempdir().unwrap();
            let write = |path: &str, text: &str| {
                let p = dir.path().join(path);
                std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                std::fs::write(&p, text.replace("COL", column)).unwrap();
            };
            for (name, kind, id) in [("Gold", "Lakehouse", "a1"), ("Wh", "Warehouse", "a2")] {
                write(
                    &format!("{name}.{kind}/.platform"),
                    &format!(
                        r#"{{"metadata": {{"type": "{kind}", "displayName": "{name}"}}, "config": {{"logicalId": "{id}"}}}}"#
                    ),
                );
            }
            for (path, code) in [
                (
                    "Wh.Warehouse/dbo/Views/a.sql",
                    "CREATE VIEW dbo.a AS SELECT CONCAT(COL, 'Direct-7001') AS r FROM Gold.dbo.people",
                ),
                (
                    "Wh.Warehouse/dbo/Views/b.sql",
                    "CREATE VIEW dbo.b AS SELECT CASE p.COL\n    WHEN 'Case-7002' THEN p.region\n  END AS r FROM Gold.dbo.people p",
                ),
                (
                    "Wh.Warehouse/dbo/Views/c.sql",
                    "CREATE VIEW dbo.c AS SELECT COL + 7003001 AS r FROM Gold.dbo.people",
                ),
                (
                    "Wh.Warehouse/dbo/StoredProcedures/d.sql",
                    "CREATE PROCEDURE dbo.d AS\nEXEC('SELECT COL FROM Gold.dbo.people WHERE COL = ''Dynamic-7004''')",
                ),
                (
                    "scripts/e.sql",
                    "SELECT p.region FROM Gold.dbo.people p\nWHERE p.COL IN ('List-7005',\n 'Next-7006') AND p.region > ''",
                ),
            ] {
                write(path, code);
            }
            let repo = dir.path().to_str().unwrap();
            let mut all = String::new();
            for format in ["json", "csv", "markdown", "mermaid"] {
                let args = ["column-lineage", "--repo", repo, "--format", format];
                all.push_str(&run_cli(&args).unwrap());
            }
            all.push_str(
                &run_cli(&["column-lineage", "--repo", repo, "--as-openlineage"]).unwrap(),
            );
            for format in ["json", "csv", "markdown"] {
                for of in [column, "region"] {
                    let args = [
                        "column-impact",
                        "--repo",
                        repo,
                        "--table",
                        "dbo.people",
                        "--column",
                        of,
                        "--format",
                        format,
                    ];
                    all.push_str(&run_cli(&args).unwrap());
                }
            }
            all
        };
        let holds = |all: &str| -> Vec<&str> {
            let quoted = VALUES.iter().copied();
            quoted.filter(|value| all.contains(value)).collect()
        };
        assert_eq!(holds(&answers("zone")), VALUES, "each is quoted");
        let masked = answers("ssn");
        assert_eq!(holds(&masked), [""; 0], "{masked}");
        assert!(masked.contains("[masked]"), "{masked}");
    }

    #[test]
    fn column_answers_and_exports_hold_no_values_of_masked_columns() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        };
        for (name, kind, id) in [("Gold", "Lakehouse", "a1"), ("Wh", "Warehouse", "a2")] {
            write(
                &format!("{name}.{kind}/.platform"),
                &format!(
                    r#"{{"metadata": {{"type": "{kind}", "displayName": "{name}"}}, "config": {{"logicalId": "{id}"}}}}"#
                ),
            );
        }
        // `ssn` is masked by the default rules.
        write(
            "Wh.Warehouse/dbo/Views/v.sql",
            "CREATE VIEW dbo.v AS SELECT CASE WHEN ssn = 'Ann-7731' THEN 1 END AS flag FROM Gold.dbo.people",
        );
        write(
            "Wh.Warehouse/dbo/Views/w.sql",
            "CREATE VIEW dbo.w AS SELECT CASE WHEN region = 'x' THEN 1 END AS flag, CONCAT(region, 'West-4410') AS r FROM Gold.dbo.people",
        );
        write(
            "Wh.Warehouse/dbo/StoredProcedures/p.sql",
            "CREATE PROCEDURE dbo.p AS\nEXEC('SELECT ssn FROM Gold.dbo.people WHERE ssn = ''Ann-7731''')",
        );
        // Values on a line that does not name the masked column.
        let case = "SELECT CASE p.ssn\n    WHEN 'Ann-7731' THEN p.region\n  END AS r FROM Gold.dbo.people p";
        write(
            "Wh.Warehouse/dbo/Views/c.sql",
            &format!("CREATE VIEW dbo.c AS {case}"),
        );
        write("scripts/case.sql", case);
        write(
            "scripts/list.sql",
            "SELECT p.region FROM Gold.dbo.people p\nWHERE p.ssn IN ('Bob-7731',\n 'Ann-7731') AND p.region > ''",
        );
        write("scripts/map.yaml", "ssn: Ann-7731\nregion: Ann-7731\n");
        // Values that became column names.
        write(
            "Wh.Warehouse/dbo/Views/wide.sql",
            "CREATE VIEW dbo.wide AS SELECT [Ann-7731] FROM (SELECT ssn, region FROM Gold.dbo.people) s PIVOT (COUNT(region) FOR ssn IN ([Ann-7731])) p",
        );
        let repo = dir.path().to_str().unwrap();
        let mut all = String::new();
        for format in ["json", "csv", "markdown", "mermaid"] {
            all.push_str(
                &run_cli(&["column-lineage", "--repo", repo, "--format", format]).unwrap(),
            );
        }
        all.push_str(&run_cli(&["column-lineage", "--repo", repo, "--as-openlineage"]).unwrap());
        for format in ["json", "csv", "markdown"] {
            for column in ["ssn", "region"] {
                let args = [
                    "column-impact",
                    "--repo",
                    repo,
                    "--table",
                    "dbo.people",
                    "--column",
                    column,
                    "--format",
                    format,
                ];
                all.push_str(&run_cli(&args).unwrap());
            }
        }
        assert!(!all.contains("7731"), "{all}");
        assert!(all.contains("[masked]"), "{all}");
        assert!(all.contains("[masked 1]"), "{all}");
        assert!(
            all.contains("case.sql") && all.contains("map.yaml"),
            "{all}"
        );
        assert!(all.contains("West-4410"), "{all}");
    }

    #[test]
    fn column_impact_gates_hold_for_typos_and_code_outside_the_answer() {
        let dir = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let p = dir.path().join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        };
        let item = |folder: &str, kind: &str, name: &str, id: &str| {
            write(
                &format!("{folder}/.platform"),
                &format!(
                    r#"{{"metadata": {{"type": "{kind}", "displayName": "{name}"}}, "config": {{"logicalId": "{id}"}}}}"#
                ),
            );
        };
        item("WH.Warehouse", "Warehouse", "WH", "a1");
        write(
            "WH.Warehouse/dbo/Tables/orders.sql",
            "CREATE TABLE dbo.orders (id int, Region varchar(10), spare int)",
        );
        let repo = dir.path().to_str().unwrap();
        let ask = |column: &str, flags: &[&str]| {
            let mut args = vec![
                "column-impact",
                "--repo",
                repo,
                "--table",
                "dbo.orders",
                "--column",
                column,
            ];
            args.extend(flags);
            run_cli(&args)
        };
        // Nothing uses it, and everything was read.
        ask("spare", &["--fail-on-impact", "--fail-on-unknown"]).unwrap();
        // The table's own definition refuses a misspelled column.
        assert!(ask("Regoin", &[]).unwrap_err().contains("no column"));
        // Without one, a typo must not look like good news.
        write(
            "WH.Warehouse/dbo/Views/names.sql",
            "CREATE VIEW dbo.names AS SELECT Name FROM dbo.customers",
        );
        let customers = |flags: &[&str]| {
            let mut args = vec!["column-impact", "--repo", repo, "--table", "dbo.customers"];
            args.extend(["--column", "Nmae"]);
            args.extend(flags);
            run_cli(&args)
        };
        for flag in ["--fail-on-impact", "--fail-on-unknown"] {
            let typo = customers(&[flag]).unwrap_err();
            assert!(typo.contains("check the spelling"), "{typo}");
        }
        assert!(customers(&[]).unwrap().contains("\"column_named\": false"));

        // Code that names neither the column nor its table still counts, and
        // is listed.
        write(
            "WH.Warehouse/dbo/StoredProcedures/runit.sql",
            "CREATE PROCEDURE dbo.run_it @s nvarchar(max) AS EXEC (@s)",
        );
        ask("spare", &["--fail-on-impact"]).unwrap();
        let gap = ask("spare", &["--fail-on-unknown"]).unwrap_err();
        assert!(gap.contains("missing"), "{gap}");
        let md = ask("spare", &["--format", "markdown"]).unwrap();
        assert!(md.contains("runit.sql:1"), "{md}");
        std::fs::remove_file(
            dir.path()
                .join("WH.Warehouse/dbo/StoredProcedures/runit.sql"),
        )
        .unwrap();
        ask("spare", &["--fail-on-unknown"]).unwrap();

        // A table nobody defined may be this one under another name.
        let other = "WH.Warehouse/dbo/Views/other.sql";
        write(
            other,
            "CREATE VIEW dbo.other AS SELECT spare FROM Old.dbo.stock",
        );
        ask("spare", &["--fail-on-impact"]).unwrap();
        let gap = ask("spare", &["--fail-on-unknown"]).unwrap_err();
        assert!(gap.contains("missing"), "{gap}");
        std::fs::remove_file(dir.path().join(other)).unwrap();
        ask("spare", &["--fail-on-unknown"]).unwrap();

        // A lakehouse table may be a shortcut to it, even with its columns
        // read, while the list of shortcuts is missing.
        item("L2.Lakehouse", "Lakehouse", "L2", "a2");
        write("L2.Lakehouse/lakehouse.metadata.json", "{}");
        item("Nb.Notebook", "Notebook", "Nb", "a3");
        write(
            "Nb.Notebook/notebook-content.py",
            "# Fabric notebook source\n\n# METADATA ********************\n\n# META {\n# META   \"dependencies\": {\"lakehouse\": {\"default_lakehouse\": \"a2\", \"default_lakehouse_name\": \"L2\"}}\n# META }\n\n# CELL ********************\n\nspark.table(\"orders_x\").select(\"spare\").show()\n",
        );
        write(
            "tables.sql",
            "CREATE TABLE dbo.orders_x (id int, spare int)",
        );
        let l2 = format!("L2={repo}/tables.sql");
        let out = ask("spare", &["--sql", &l2]).unwrap();
        assert!(out.contains("unread_table"), "{out}");
        assert!(ask("spare", &["--sql", &l2, "--fail-on-unknown"]).is_err());
        for path in ["L2.Lakehouse", "Nb.Notebook"] {
            std::fs::remove_dir_all(dir.path().join(path)).unwrap();
        }
        std::fs::remove_file(dir.path().join("tables.sql")).unwrap();

        // An item folder nobody can place is named, here and in a comparison.
        write("Load.Notebook/notebook-content.py", "print('spare')");
        let lost = ask("spare", &["--fail-on-unknown"]).unwrap_err();
        assert!(lost.contains("missing"), "{lost}");
        assert!(ask("spare", &[]).unwrap().contains("Load.Notebook"));
        let diff = run_cli(&[
            "git-diff", "--sample", "--repo", repo, "--format", "markdown",
        ]);
        assert!(diff.unwrap().contains("Load.Notebook"));
    }

    #[test]
    fn snapshot_and_diff_channels_and_gates() {
        let dir = tempfile::tempdir().unwrap();
        let snap_path = dir.path().join("baseline.json");
        let msg = run_cli(&[
            "snapshot",
            "--sample",
            "--output",
            snap_path.to_str().unwrap(),
        ])
        .unwrap();
        assert!(msg.contains("wrote tenant baseline snapshot"));
        assert!(snap_path.exists());

        // Diff identical snapshot against itself -> no drift
        let clean = run_cli(&[
            "diff",
            "--baseline",
            snap_path.to_str().unwrap(),
            "--current",
            snap_path.to_str().unwrap(),
            "--fail-on-drift",
            "--fail-on-regressions",
        ])
        .unwrap();
        let clean_v: serde_json::Value = serde_json::from_str(&clean).unwrap();
        assert_eq!(clean_v["has_drift"], false);

        // Built-in sample diff across all 4 channels
        let md = run_cli(&["diff", "--sample", "--channel", "markdown"]).unwrap();
        assert!(md.contains('#'));

        let slack = run_cli(&["diff", "--sample", "--channel", "slack"]).unwrap();
        let slack_v: serde_json::Value = serde_json::from_str(&slack).unwrap();
        assert!(slack_v["blocks"].is_array());

        let teams = run_cli(&["diff", "--sample", "--channel", "teams"]).unwrap();
        let teams_v: serde_json::Value = serde_json::from_str(&teams).unwrap();
        assert_eq!(teams_v["type"], "AdaptiveCard");

        // Also works via --format slack / --format teams
        let slack_fmt = run_cli(&["diff", "--sample", "--format", "slack"]).unwrap();
        assert!(
            serde_json::from_str::<serde_json::Value>(&slack_fmt).unwrap()["blocks"].is_array()
        );

        // Gate failure on built-in sample drift/regressions
        let drift_err = run_cli(&["diff", "--sample", "--fail-on-drift"]).unwrap_err();
        assert!(drift_err.contains("tenant drift check failed"));
    }

    #[test]
    fn capacity_metrics_and_onelake_files_cli() {
        let cap_json = run_cli(&["capacity-metrics", "--sample", "--sku", "F32"]).unwrap();
        let cap_v: serde_json::Value = serde_json::from_str(&cap_json).unwrap();
        assert_eq!(cap_v["current_sku"], "F32");
        assert!(
            !cap_v["chargeback_by_workspace"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let cap_md = run_cli(&["capacity-metrics", "--sample", "--format", "markdown"]).unwrap();
        assert!(cap_md.contains("larkspur-prod-f64"));

        let cap_csv = run_cli(&["capacity-metrics", "--sample", "--format", "csv"]).unwrap();
        assert!(!cap_csv.is_empty());

        // An entered price replaces the sample's, in its own currency.
        let euro = run_cli(&[
            "capacity-metrics",
            "--sample",
            "--price",
            "0.25",
            "--currency",
            "eur",
        ])
        .unwrap();
        let euro: serde_json::Value = serde_json::from_str(&euro).unwrap();
        assert_eq!(euro["price"]["currency"], "EUR");
        assert_eq!(euro["price"]["per_cu_hour"], 0.25);
        assert!(euro["right_sizing"]["recommended_monthly_reserved"].is_null());
        assert!(euro["total_storage_cost"].is_null());

        let files_json =
            run_cli(&["onelake-files", "--sample", "--lakehouse", "lh_custom"]).unwrap();
        let files_v: serde_json::Value = serde_json::from_str(&files_json).unwrap();
        assert_eq!(files_v["lakehouse"], "lh_custom");
        assert!(files_v["total_files"].as_u64().unwrap() >= 3);
        assert!(files_v["cross_env_leak_count"].as_u64().unwrap() >= 1);

        let files_md = run_cli(&["onelake-files", "--sample", "--format", "markdown"]).unwrap();
        assert!(files_md.contains("read_parquet") || files_md.contains("Files/"));
    }

    #[test]
    fn run_ops_plan_and_stderr_triage() {
        let plan_json = run_cli(&[
            "run-ops",
            "--sample",
            "--action",
            "metadata-sync",
            "--table",
            "dbo.orders",
        ])
        .unwrap();
        let plan_v: serde_json::Value = serde_json::from_str(&plan_json).unwrap();
        assert_eq!(plan_v["method"], "POST");
        assert!(plan_v["url"].as_str().unwrap().contains("refreshMetadata"));

        let cancel_md = run_cli(&[
            "run-ops", "--sample", "--action", "cancel", "--format", "markdown",
        ])
        .unwrap();
        assert!(cancel_md.contains("Fabric Run Operation Plan"));

        let dir = tempfile::tempdir().unwrap();
        let stderr_path = dir.path().join("driver.stderr");
        std::fs::write(
            &stderr_path,
            "ERROR Executor: Exception in task 4.0\njava.lang.OutOfMemoryError: Java heap space\n",
        )
        .unwrap();
        let triage_json =
            run_cli(&["run-ops", "--stderr-file", stderr_path.to_str().unwrap()]).unwrap();
        let triage_v: serde_json::Value = serde_json::from_str(&triage_json).unwrap();
        assert_eq!(triage_v["category"], "OutOfMemory");
    }

    #[test]
    fn freshness_sla_and_tenant_audit_cli() {
        let fresh_json = run_cli(&["freshness", "--sample"]).unwrap();
        let fresh_v: serde_json::Value = serde_json::from_str(&fresh_json).unwrap();
        assert_eq!(fresh_v["total_rules"], 3);
        assert!(fresh_v["breached_rules"].as_u64().unwrap() >= 1);
        assert_eq!(fresh_v["silent_zero_row_breaches"], 1);

        let breach_err = run_cli(&["freshness", "--sample", "--fail-on-breach"]).unwrap_err();
        assert!(breach_err.contains("freshness SLA check failed"));

        let audit_json = run_cli(&["tenant-audit", "--sample", "--stale-days", "30"]).unwrap();
        let audit_v: serde_json::Value = serde_json::from_str(&audit_json).unwrap();
        assert!(!audit_v["findings"].as_array().unwrap().is_empty());
        assert!(
            !audit_v["orphaned_workspaces"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let audit_md = run_cli(&["tenant-audit", "--sample", "--format", "markdown"]).unwrap();
        assert!(audit_md.contains("PublishToWeb") || audit_md.contains("Governance"));
    }

    #[test]
    fn git_ops_deploy_plan_and_schedule_apply_cli() {
        let commit_json = run_cli(&["git-ops", "--sample", "--op", "commit"]).unwrap();
        let commit_v: serde_json::Value = serde_json::from_str(&commit_json).unwrap();
        assert!(commit_v["url"].as_str().unwrap().contains("commitToGit"));

        let update_md = run_cli(&[
            "git-ops",
            "--sample",
            "--op",
            "update",
            "--conflict-policy",
            "prefer-remote",
            "--format",
            "markdown",
        ])
        .unwrap();
        assert!(update_md.contains("updateFromGit"));
        assert!(update_md.contains("PreferRemote"));

        let deploy_json = run_cli(&["deploy-plan", "--sample"]).unwrap();
        let deploy_v: serde_json::Value = serde_json::from_str(&deploy_json).unwrap();
        assert!(deploy_v["url"].as_str().unwrap().contains("/deploy"));
        assert_eq!(deploy_v["blocked"], false);
        assert!(
            !deploy_v["smoke_test_queries"]
                .as_array()
                .unwrap()
                .is_empty()
        );

        let sched_json = run_cli(&["schedule-apply", "--sample"]).unwrap();
        let sched_v: serde_json::Value = serde_json::from_str(&sched_json).unwrap();
        assert!(!sched_v["patches"].as_array().unwrap().is_empty());

        let sched_md = run_cli(&["schedule-apply", "--sample", "--format", "markdown"]).unwrap();
        assert!(sched_md.contains("PATCH"));
    }
}
