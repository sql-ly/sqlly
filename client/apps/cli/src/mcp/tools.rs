use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListDatabasesRequest {
    /// Connection name or id from list_connections.
    pub connection: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListSchemasRequest {
    /// Connection name or id from list_connections.
    pub connection: String,
    pub database: Option<String>,
}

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
pub struct ListRelationshipsRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Optional `schema.table` or bare table name to filter relationships.
    pub table: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetSampleRowsRequest {
    pub connection: String,
    pub database: Option<String>,
    /// `schema.table` or bare table name.
    pub table: String,
    /// Max rows, 1..=20 (also capped by policy.max_rows).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExplainQueryRequest {
    pub connection: String,
    pub database: Option<String>,
    /// A single SELECT (or WITH … SELECT) to explain without executing.
    pub sql: String,
    /// When true, return the engine's raw EXPLAIN document instead of the parsed summary.
    pub raw: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchAcrossTablesRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Value to search for across text columns.
    pub value: String,
    /// Match mode: `contains` (default) or `exact`.
    pub mode: Option<String>,
    /// Maximum tables to scan, 1..=50 (default 50).
    pub max_tables: Option<usize>,
    /// Maximum hits to return, 1..=100 (default 100).
    pub max_hits: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SchemaContextRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Optional schema name to scope the summary.
    pub schema: Option<String>,
    /// Approximate token budget, 256..=8000 (default 2000).
    pub budget: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ReadonlyQueryRequest {
    pub connection: String,
    pub database: Option<String>,
    /// A single SELECT (or WITH … SELECT), or one DAX query on a semantic model. Anything else is refused without executing.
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
    /// Target Fabric SQL surface: `"warehouse"` (default), `"sql-endpoint"`, `"snapshot"` or `"sql-database"`.
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricSchemaCompareRequest {
    /// CREATE statements of the schema you want.
    pub source_sql: Option<String>,
    /// CREATE statements of the warehouse to bring up to it.
    pub target_sql: Option<String>,
    /// Use the built-in sample for a script that is left out.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricSchemaDependenciesRequest {
    /// CREATE statements of tables, views, functions and procedures.
    pub sql: Option<String>,
    /// Only relations from or to this object, as `schema.name`.
    pub object: Option<String>,
    /// Use the built-in sample when `sql` is left out.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricSchemaMigrationCheckRequest {
    /// CREATE statements from SQL Server, Azure SQL or Synapse.
    pub sql: Option<String>,
    /// Use the built-in sample when `sql` is left out.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricBpaRequest {
    /// Use the built-in synthetic Larkspur sample semantic model instead of live Fabric APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricColumnImpactRequest {
    /// Table, view or model table: `orders`, `dbo.orders` or `GoldLakehouse.dbo.orders`. A name that fits several is refused with the full names to choose from.
    pub table: String,
    /// Column to drop or rename (e.g. `"discount_pct"`).
    pub column: String,
    /// `"impact"` (default): what depends on the column. `"sources"`: where it comes from.
    pub direction: Option<String>,
    /// A Fabric Git folder inside the project folder, read instead of the live service.
    pub repo: Option<String>,
    /// Live mode: one workspace, by ID or name. All workspaces when omitted.
    pub workspace: Option<String>,
    /// `"json"` (default) or `"markdown"`.
    pub format: Option<String>,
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
    /// Costs are null unless it has `price`:
    /// `{"per_cu_hour":0.2,"currency":"USD","region":"westus2"}`.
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

#[derive(Debug, Deserialize, JsonSchema)]
pub struct DiffSchemasRequest {
    /// Left connection name or id from list_connections.
    pub left_connection: String,
    /// Right connection name or id from list_connections.
    pub right_connection: String,
    pub left_database: Option<String>,
    pub right_database: Option<String>,
    /// Optional schema name to scope the diff on both sides.
    pub schema: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CompareTableDataRequest {
    pub left_connection: String,
    /// `schema.table` or bare table name on the left connection.
    pub left_table: String,
    pub right_connection: String,
    /// `schema.table` or bare table name on the right connection.
    pub right_table: String,
    /// One or more key column names used to sort and align rows on both sides.
    pub key_columns: Vec<String>,
    pub left_database: Option<String>,
    pub right_database: Option<String>,
    /// Maximum rows to scan per side, 1..=1000 (default 500).
    pub max_rows: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ProfileTableRequest {
    pub connection: String,
    pub database: Option<String>,
    /// `schema.table` or bare table name.
    pub table: String,
    /// Maximum rows to sample for profiling, 10..=2000 (default 500).
    pub sample_limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CompareQueryPlansRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Original SELECT (or WITH … SELECT) query to use as the baseline.
    pub baseline_sql: String,
    /// Rewritten SELECT (or WITH … SELECT) query to compare against the baseline.
    pub candidate_sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectIndexesRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Optional `schema.table` or bare table name to focus on one table.
    pub table: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ListCodeObjectsRequest {
    pub connection: String,
    pub database: Option<String>,
    pub schema: Option<String>,
    /// Optional filter: `view`, `function`, `procedure`, `routine`, or `trigger`.
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetObjectDdlRequest {
    pub connection: String,
    pub database: Option<String>,
    /// `schema.object` or bare object name.
    pub object: String,
    /// Optional kind: `table` (default), `view`, `function`, `procedure`, or `type`.
    pub kind: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ImpactAnalysisRequest {
    pub connection: String,
    pub database: Option<String>,
    /// `schema.table` or bare table name.
    pub table: String,
    /// Optional column name to narrow the blast-radius analysis.
    pub column: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SimulateWriteRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Exactly one plain INSERT, UPDATE, DELETE or MERGE. It is run and rolled back.
    pub sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GenerateMigrationSqlRequest {
    /// Source (desired) connection name or id from list_connections.
    pub left_connection: String,
    /// Target connection name or id from list_connections.
    pub right_connection: String,
    pub left_database: Option<String>,
    pub right_database: Option<String>,
    /// Optional schema name to scope the migration diff.
    pub schema: Option<String>,
    /// Include DROP TABLE / DROP COLUMN statements (default false).
    pub include_drops: Option<bool>,
    /// Include rollback / DOWN SQL statements (default true).
    pub include_rollback: Option<bool>,
    /// Wrap generated migration in a transaction (default true).
    pub wrap_in_transaction: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FindJoinPathRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Starting table (`schema.table` or bare table name).
    pub from_table: String,
    /// Destination table (`schema.table` or bare table name).
    pub to_table: String,
    /// Maximum foreign-key hops to search, 1..=6 (default 4).
    pub max_hops: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CheckReferentialIntegrityRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Optional `schema.table` or bare table name to scope the check.
    pub table: Option<String>,
    /// Also check naming-convention soft foreign keys (default false).
    pub include_soft_fks: Option<bool>,
    /// Maximum FK relationships to check, 1..=50 (default 20).
    pub max_checks: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct InspectServerActivityRequest {
    pub connection: String,
    pub database: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct GetErDiagramRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Optional schema name to scope the diagram.
    pub schema: Option<String>,
    /// Optional focal table (`schema.table` or bare table name) for a neighborhood subgraph.
    pub focus_table: Option<String>,
    /// Neighborhood hop depth around `focus_table`, 1..=4 (default 2).
    pub hops: Option<usize>,
    /// Output format: `mermaid` (default), `dbml`, or `dot`.
    pub format: Option<String>,
    /// Maximum tables to include, 1..=100 (default 40).
    pub max_tables: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LintSqlRequest {
    /// Optional connection name or id from list_connections used to infer the SQL dialect.
    pub connection: Option<String>,
    pub database: Option<String>,
    /// Explicit SQL dialect (e.g. `postgres`, `tsql`, `mysql`, `sqlite`, `snowflake`, `clickhouse`, `oracle`, `duckdb`).
    pub dialect: Option<String>,
    /// SQL statement(s) to parse and lint offline without executing.
    pub sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TranslateSqlRequest {
    /// SQL statement(s) to translate between dialects.
    pub sql: String,
    /// Source SQL dialect (e.g. `postgres`, `tsql`, `mysql`, `sqlite`, `snowflake`, `oracle`, `duckdb`).
    pub source_dialect: String,
    /// Target SQL dialect (e.g. `postgres`, `tsql`, `mysql`, `sqlite`, `snowflake`, `oracle`, `duckdb`).
    pub target_dialect: String,
}

#[derive(Debug, Default, Deserialize, JsonSchema)]
pub struct ListConnectionsRequest {
    /// Local, Dev, Test, Staging or Production.
    pub environment: Option<String>,
    pub client: Option<String>,
    pub project: Option<String>,
    /// Part of a server or host name.
    pub server: Option<String>,
    /// Such as "postgres" or "sql server".
    pub engine: Option<String>,
    /// Matches name, server, database, client or project.
    pub search: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ConnectionRequest {
    pub connection: String,
    pub database: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SearchSchemaRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Plain words, such as "refunded invoices by customer".
    pub query: String,
    /// Most tables to return (default 10).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OptionalTableRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Only relationships of this table. Leave out for all of them.
    pub table: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PlanJoinsRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Two or more tables. The first one is the FROM table.
    pub tables: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TaskContextRequest {
    pub connection: String,
    pub database: Option<String>,
    /// What you are about to write or answer.
    pub task: String,
    /// Approximate token budget, 256..=8000 (default 1200).
    pub budget: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TraceObjectRequest {
    pub connection: String,
    pub database: Option<String>,
    /// A table, view, procedure or function.
    pub object: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SqlRequest {
    pub connection: String,
    pub database: Option<String>,
    /// One statement. It is not executed.
    pub sql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BlastRadiusRequest {
    pub connection: String,
    pub database: Option<String>,
    /// The table you are thinking of changing.
    pub table: String,
    /// The condition of the change, without WHERE. Leave out for every row.
    pub filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RememberRequest {
    pub connection: String,
    pub database: Option<String>,
    /// The term or fact, such as "churned customer".
    pub title: String,
    /// What it means here. Only save what the user confirmed or the data proved.
    pub text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RecallRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Only notes that mention one of these words.
    pub about: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ForgetRequest {
    pub connection: String,
    /// The id shown by recall.
    #[schemars(with = "String")]
    pub id: uuid::Uuid,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct TraceRowsRequest {
    pub connection: String,
    pub database: Option<String>,
    /// The first table with its alias, such as "Orders o".
    pub from: String,
    /// Each join in order, such as "JOIN Customers c ON c.Id = o.CustomerId".
    #[serde(default)]
    pub joins: Vec<String>,
    /// Each WHERE condition in order, without the word WHERE.
    #[serde(default)]
    pub filters: Vec<String>,
    /// What identifies a row of the first table, such as "o.OrderID". Needed to
    /// tell lost rows from repeated ones.
    pub key: Option<String>,
    /// Follow only these rows, such as "o.OrderID = 10248".
    pub only: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct CompareQueriesRequest {
    pub connection: String,
    pub database: Option<String>,
    /// The query as it was.
    pub before: String,
    /// The rewritten query.
    pub after: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RowStoryRequest {
    pub connection: String,
    pub database: Option<String>,
    pub table: String,
    /// The primary key value, one per key column in key order.
    pub key: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct Period {
    /// First day, included: 2026-01-01.
    pub from: String,
    /// Day after the last, not included: 2026-04-01.
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ExplainChangeRequest {
    pub connection: String,
    pub database: Option<String>,
    /// A table, or a table with joins: "Orders o JOIN Customers c ON ...".
    pub table: String,
    /// What to add up, such as "Quantity * UnitPrice". Leave out to count rows.
    pub measure: Option<String>,
    pub date_column: String,
    pub before: Period,
    pub after: Period,
    /// One to eight columns to break the change down by.
    pub dimensions: Vec<String>,
    /// Extra condition for both periods, without WHERE.
    pub filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenDiagramRequest {
    pub connection: String,
    pub database: Option<String>,
    /// Tables to draw. Leave out to draw the whole database.
    #[serde(default)]
    pub tables: Vec<String>,
    /// Also draw every table directly linked to them.
    pub include_related: Option<bool>,
    pub title: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ResultView {
    Grid,
    Chart,
    Pivot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ChartKind {
    Bar,
    Line,
    Area,
    Scatter,
    Histogram,
    Pie,
    Donut,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ChartOptions {
    pub kind: ChartKind,
    /// Result column for the labels or the x axis.
    pub label: Option<String>,
    /// Result columns to plot.
    #[serde(default)]
    pub values: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum PivotAggregate {
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PivotOptions {
    /// Result columns down the side.
    pub rows: Vec<String>,
    /// Result columns across the top.
    #[serde(default)]
    pub columns: Vec<String>,
    /// Result column to total.
    pub value: String,
    pub aggregate: PivotAggregate,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OpenResultWindowRequest {
    pub connection: String,
    pub database: Option<String>,
    /// One SELECT. SQLLY runs it read-only and shows only its result.
    pub sql: String,
    /// How to show it (default grid).
    pub view: Option<ResultView>,
    /// For view "chart".
    pub chart: Option<ChartOptions>,
    /// For view "pivot".
    pub pivot: Option<PivotOptions>,
    /// Window title.
    pub title: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RunAppCommandRequest {
    /// The connection the tool should open on.
    pub connection: String,
    /// An id from list_app_commands.
    pub command: String,
}

impl OpenResultWindowRequest {
    /// The comment lines that tell SQLLY how to show the result.
    pub fn directives(&self) -> Result<Vec<String>, String> {
        // A name with a separator in it could not be read back.
        let clean = |name: &str| {
            let name = name.trim();
            if name.is_empty() || name.contains([';', ',', ':', '\n', '\r']) {
                Err(format!(
                    "\"{name}\" cannot be used as a column name here; give it a plain alias in the SQL"
                ))
            } else {
                Ok(name.to_string())
            }
        };
        let list = |names: &[String]| -> Result<String, String> {
            Ok(names
                .iter()
                .map(|name| clean(name))
                .collect::<Result<Vec<_>, _>>()?
                .join(", "))
        };
        match self.view.unwrap_or(ResultView::Grid) {
            ResultView::Grid => Ok(vec!["-- sqlly view: grid".into()]),
            ResultView::Chart => {
                let mut out = vec!["-- sqlly view: chart".to_string()];
                if let Some(chart) = &self.chart {
                    let kind = format!("{:?}", chart.kind).to_lowercase();
                    let mut line = format!("-- sqlly chart: kind:{kind}");
                    if let Some(label) = &chart.label {
                        line.push_str(&format!("; label:{}", clean(label)?));
                    }
                    if !chart.values.is_empty() {
                        line.push_str(&format!("; values:{}", list(&chart.values)?));
                    }
                    out.push(line);
                }
                Ok(out)
            }
            ResultView::Pivot => {
                let pivot = self
                    .pivot
                    .as_ref()
                    .ok_or("view \"pivot\" needs pivot: rows, value and aggregate")?;
                if pivot.rows.is_empty() {
                    return Err("a pivot needs at least one row column".into());
                }
                let mut line = format!("-- sqlly pivot: row:{}", list(&pivot.rows)?);
                if !pivot.columns.is_empty() {
                    line.push_str(&format!("; column:{}", list(&pivot.columns)?));
                }
                let aggregate = format!("{:?}", pivot.aggregate).to_lowercase();
                line.push_str(&format!("; value:{}:{aggregate}", clean(&pivot.value)?));
                Ok(vec!["-- sqlly view: pivot".into(), line])
            }
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoListRequest {
    /// Connection name or id from list_connections (must be an Azure Data Explorer or Fabric Eventhouse connection).
    pub connection: String,
    /// Database to use; the connection's own when omitted. list_databases names them.
    pub database: Option<String>,
    /// Keep only names, folders or docstrings that contain this text.
    pub filter: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoTableRequest {
    /// Connection name or id from list_connections (must be an Azure Data Explorer or Fabric Eventhouse connection).
    pub connection: String,
    /// Database to use; the connection's own when omitted. list_databases names them.
    pub database: Option<String>,
    /// Table or materialized view name, exactly as listed.
    pub table: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoSampleRequest {
    /// Connection name or id from list_connections (must be an Azure Data Explorer or Fabric Eventhouse connection).
    pub connection: String,
    /// Database to use; the connection's own when omitted. list_databases names them.
    pub database: Option<String>,
    /// Table or materialized view name, exactly as listed.
    pub table: String,
    /// Rows to return (1..=20, default 5; policy may lower it).
    pub rows: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoQueryRequest {
    /// Connection name or id from list_connections (must be an Azure Data Explorer or Fabric Eventhouse connection).
    pub connection: String,
    /// Database to use; the connection's own when omitted. list_databases names them.
    pub database: Option<String>,
    /// One KQL query, with the let statements it needs.
    pub kql: String,
    /// Max rows to return (policy may lower it).
    pub max_rows: Option<usize>,
    /// Seconds before the query is cancelled (1..=300, default 60).
    pub timeout_seconds: Option<u64>,
    /// Return only the query's cost figures, not its rows. The query still runs.
    pub statistics_only: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoKqlRequest {
    /// Connection name or id from list_connections (must be an Azure Data Explorer or Fabric Eventhouse connection).
    pub connection: String,
    /// Database to use; the connection's own when omitted. list_databases names them.
    pub database: Option<String>,
    /// One KQL query, with the let statements it needs.
    pub kql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoLintRequest {
    /// Connection name or id whose schema to check against; names are not checked when omitted.
    pub connection: Option<String>,
    /// Database to use; the connection's own when omitted. list_databases names them.
    pub database: Option<String>,
    /// KQL to check.
    pub kql: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct KustoFormatRequest {
    /// KQL query to format.
    pub kql: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(json: serde_json::Value) -> OpenResultWindowRequest {
        let mut base = serde_json::json!({"connection": "dev", "sql": "SELECT 1"});
        base.as_object_mut()
            .unwrap()
            .extend(json.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn views_become_directives() {
        assert_eq!(
            request(serde_json::json!({})).directives().unwrap(),
            ["-- sqlly view: grid"]
        );
        assert_eq!(
            request(serde_json::json!({"view": "chart", "chart": {"kind": "bar", "label": "Month", "values": ["Sales"]}}))
                .directives()
                .unwrap(),
            [
                "-- sqlly view: chart",
                "-- sqlly chart: kind:bar; label:Month; values:Sales"
            ]
        );
        assert_eq!(
            request(serde_json::json!({"view": "pivot", "pivot": {"rows": ["Country"], "columns": ["Year"], "value": "Sales", "aggregate": "sum"}}))
                .directives()
                .unwrap(),
            [
                "-- sqlly view: pivot",
                "-- sqlly pivot: row:Country; column:Year; value:Sales:sum"
            ]
        );
    }

    #[test]
    fn a_name_cannot_smuggle_in_another_line() {
        let request = request(
            serde_json::json!({"view": "chart", "chart": {"kind": "bar", "label": "a\nDROP TABLE t"}}),
        );
        assert!(request.directives().is_err());
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceTableRequest {
    /// Connection name or id from list_connections (must be a Lance / LanceDB connection).
    pub connection: String,
    /// Table name inside the LanceDB database (or `.lance` dataset name).
    pub table: String,
    /// Optional dataset version to inspect (defaults to latest).
    pub version: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceVersionsRequest {
    pub connection: String,
    pub table: String,
    /// Max versions to return (1..=200, default 50).
    pub limit: Option<usize>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceVectorSearchRequest {
    pub connection: String,
    pub table: String,
    /// Query vector as an array of floats matching the target vector column's dimensionality.
    pub vector: Vec<f32>,
    /// Target vector column name (optional when the table has a single vector column).
    pub column: Option<String>,
    /// Top-K results to return (1..=100, default 10).
    pub limit: Option<usize>,
    /// Distance metric: `l2`, `cosine`, or `dot` (default `l2`).
    pub metric: Option<String>,
    /// Optional SQL WHERE filter expression.
    pub filter: Option<String>,
    /// Apply `filter` before vector search (default true).
    pub prefilter: Option<bool>,
    /// Bypass ANN indexes for an exact brute-force scan (default false).
    pub exact: Option<bool>,
    /// IVF partitions to probe (`nprobes`, ANN mode only).
    pub nprobes: Option<u32>,
    /// Reranking multiplier (`refine_factor`, ANN mode only).
    pub refine_factor: Option<u32>,
    /// HNSW search beam width (`ef`, ANN mode only).
    pub ef: Option<u32>,
    /// Skip unindexed delta rows (`fast_search`, ANN mode only).
    pub fast_search: Option<bool>,
    /// Optional inclusive lower distance bound.
    pub distance_min: Option<f32>,
    /// Optional exclusive upper distance bound.
    pub distance_max: Option<f32>,
    /// Optional pinned dataset version.
    pub version: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceFtsSearchRequest {
    pub connection: String,
    pub table: String,
    /// Full-text search query string.
    pub query: String,
    /// Optional indexed text column name.
    pub column: Option<String>,
    /// Max rows to return (1..=100, default 10).
    pub limit: Option<usize>,
    /// Optional SQL WHERE filter expression.
    pub filter: Option<String>,
    /// Optional pinned dataset version.
    pub version: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceExplainSearchRequest {
    pub connection: String,
    pub table: String,
    pub vector: Vec<f32>,
    pub column: Option<String>,
    pub limit: Option<usize>,
    pub metric: Option<String>,
    pub filter: Option<String>,
    pub prefilter: Option<bool>,
    pub exact: Option<bool>,
    pub nprobes: Option<u32>,
    pub refine_factor: Option<u32>,
    pub ef: Option<u32>,
    /// When true, execute the query to collect runtime metrics (`EXPLAIN ANALYZE`).
    pub analyze: Option<bool>,
    pub version: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceHybridSearchRequest {
    /// Connection name or id from list_connections (must be a Lance / LanceDB connection).
    pub connection: String,
    pub table: String,
    /// Query vector as an array of floats matching the target vector column's dimensionality.
    pub vector: Vec<f32>,
    /// Full-text search query string.
    pub query: String,
    /// Target vector column name (optional when the table has a single vector column).
    pub vector_column: Option<String>,
    /// FTS-indexed text column name (optional when the table has a single FTS index).
    pub text_column: Option<String>,
    /// Top-K fused results to return (1..=100, default 10).
    pub limit: Option<usize>,
    /// Distance metric for the vector leg: `l2`, `cosine`, `dot`, or `hamming` (default `l2`).
    pub metric: Option<String>,
    /// RRF rank constant k (default 60). Ignored when `vector_weight` is set.
    pub rrf_k: Option<u32>,
    /// Use weighted linear fusion instead of RRF, with vector weight in 0.0..=1.0 (FTS weight = 1 - vector_weight).
    pub vector_weight: Option<f32>,
    /// Optional SQL WHERE filter expression.
    pub filter: Option<String>,
    /// Apply `filter` before search (default true).
    pub prefilter: Option<bool>,
    /// Bypass ANN indexes for an exact brute-force scan on the vector leg (default false).
    pub exact: Option<bool>,
    pub nprobes: Option<u32>,
    pub refine_factor: Option<u32>,
    pub ef: Option<u32>,
    pub fast_search: Option<bool>,
    /// Optional pinned dataset version.
    pub version: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceDiagnoseMissRequest {
    /// Connection name or id from list_connections (must be a Lance / LanceDB connection).
    pub connection: String,
    pub table: String,
    /// Query vector as an array of floats matching the target vector column's dimensionality.
    pub vector: Vec<f32>,
    /// Column holding the stable record ID.
    pub id_column: String,
    /// Expected record ID that was missing from (or demoted in) top-K results.
    pub expected_id: String,
    /// Target vector column name (optional when the table has a single vector column).
    pub vector_column: Option<String>,
    /// Optional text column name to inspect for null/empty text and duplicate crowding.
    pub text_column: Option<String>,
    /// Top-K cutoff to diagnose (1..=100, default 10).
    pub limit: Option<usize>,
    /// Distance metric: `l2`, `cosine`, `dot`, or `hamming` (default `l2`).
    pub metric: Option<String>,
    /// Optional SQL WHERE filter expression that was applied to the search.
    pub filter: Option<String>,
    /// Whether `filter` ran as a prefilter (default true) or postfilter (false).
    pub prefilter: Option<bool>,
    /// Whether the search ran in exact mode (default false = ANN).
    pub exact: Option<bool>,
    pub nprobes: Option<u32>,
    pub refine_factor: Option<u32>,
    pub ef: Option<u32>,
    /// Optional pinned dataset version.
    pub version: Option<u64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct LanceSqlRequest {
    /// Connection name or id from list_connections (must be a Lance / LanceDB connection).
    pub connection: String,
    /// A single read-only DataFusion SELECT (or WITH … SELECT / EXPLAIN SELECT) query. Mutations and DDL are refused. Supports vector UDFs: `cosine_distance`, `l2_distance`, `dot_product`, `hamming_distance`.
    pub sql: String,
    /// Max rows to return (1..=100, policy may lower it; default 50).
    pub limit: Option<usize>,
    /// Optional pinned dataset version applied to referenced tables.
    pub version: Option<u64>,
}
