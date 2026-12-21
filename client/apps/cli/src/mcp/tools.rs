use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListTablesRequest {
    /// Connection name or id from list_connections.
    pub connection: String,
    pub database: Option<String>,
    pub schema: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DescribeTableRequest {
    pub connection: String,
    pub database: Option<String>,
    /// `schema.table` or bare table name.
    pub table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SchemaContextRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Approximate token budget, 256..=8000 (default 2000).
    pub budget: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadonlyQueryRequest {
    pub connection: String,
    pub database: Option<String>,
    /// A single SELECT (or WITH … SELECT). Anything else is refused without executing.
    pub sql: String,
    /// Max rows, ≤ 100 (policy may lower it).
    pub limit: Option<usize>,
    /// Max characters per cell, ≤ 2000.
    pub cell_char_limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EstimateQueryRequest {
    pub connection: String,
    pub database: Option<String>,
    /// SQL statement to estimate without executing (BigQuery dry-run or Snowflake zero-credit EXPLAIN USING JSON).
    pub sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenInAppRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Optional SQL to place in the new query tab.
    pub sql: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProposeWriteRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Exact SQL to propose. It is NOT executed here; SQLLY shows it to the user for confirmation.
    pub sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProposalStatusRequest {
    #[schemars(with = "String")]
    pub id: uuid::Uuid,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricInventoryRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
    /// Optional workspace ID or display name filter.
    pub workspace: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricSearchRequest {
    /// Literal text or regular expression to search across decoded Fabric item definitions.
    pub pattern: String,
    /// Treat `pattern` as a regular expression (default: false).
    pub regex: Option<bool>,
    /// Match case sensitively (default: false).
    pub case_sensitive: Option<bool>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricLineageRequest {
    /// Optional item ID or display name to focus the lineage graph on (upstream & downstream).
    pub item_id: Option<String>,
    /// Output format: `"json"` (default) or `"mermaid"`.
    pub format: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricHotspotsRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricPreflightRequest {
    /// Source deployment stage name (e.g. `"Development"`, `"Test"`). Defaults to the first stage.
    pub from_stage: Option<String>,
    /// Target deployment stage name (e.g. `"Test"`, `"Production"`). Defaults to the next stage.
    pub to_stage: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricTableHealthRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live OneLake Delta logs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricDirectLakeRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricDeltaHistoryRequest {
    /// Optional Delta table name (e.g. `"orders"` or `"Tables/orders"`).
    pub table: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live OneLake Delta logs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricTsqlLintRequest {
    /// T-SQL script or query to lint for Microsoft Fabric compatibility.
    pub sql: String,
    /// Target Fabric SQL surface: `"warehouse"` (default) or `"sql-endpoint"`.
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricBpaRequest {
    /// Use the built-in synthetic Larkspur sample semantic model instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricColumnImpactRequest {
    /// Delta/SQL table name (e.g. `"dbo.orders"` or `"orders"`).
    pub table: String,
    /// Column name being evaluated for drop or rename (e.g. `"discount_pct"`).
    pub column: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricEffectiveAccessRequest {
    /// Optional principal ID, display name, or UPN filter (e.g. `"alice"`).
    pub principal: Option<String>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricMaintenancePlanRequest {
    /// Delta VACUUM retention window in hours (default: 168).
    pub retention_hours: Option<u32>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live OneLake Delta logs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricScheduleOptimizeRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricCapacityMetricsRequest {
    /// Optional JSON-encoded `CapacityMetricsInput` bundle to analyze directly.
    pub input_json: Option<String>,
    /// Optional F-SKU override (e.g. `"F32"`, `"F64"`, `"F128"`).
    pub sku: Option<String>,
    /// Use the built-in synthetic Larkspur sample capacity metrics instead of providing `input_json`.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricFreshnessSlaRequest {
    /// Optional JSON-encoded freshness SLA input (`rules`, `observations`, optional `fallback_events`, optional `now_utc`).
    pub input_json: Option<String>,
    /// Use the built-in synthetic Larkspur sample freshness SLA rules, Delta observations, and fallback events.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricTenantAuditRequest {
    /// Optional JSON-encoded `TenantGovernanceInput` bundle to audit directly.
    pub input_json: Option<String>,
    /// Optional override for stale item lookback window in days.
    pub stale_lookback_days: Option<i64>,
    /// Optional override for Entra credential expiry warning window in days.
    pub credential_warning_days: Option<i64>,
    /// Use the built-in synthetic Larkspur sample tenant governance snapshot.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricOneLakeFilesRequest {
    /// Optional JSON-encoded OneLake `Files/` input (`workspace`, `lakehouse`, `entries`, optional `shortcuts`).
    pub input_json: Option<String>,
    /// Optional workspace name/ID override.
    pub workspace: Option<String>,
    /// Optional lakehouse name/ID override.
    pub lakehouse: Option<String>,
    /// Use the built-in synthetic Larkspur sample OneLake `Files/` entries and shortcut checks.
    pub sample: Option<bool>,
}
