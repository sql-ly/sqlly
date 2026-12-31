//! Synthetic sample tenant ("Larkspur Outfitters"): deterministic, fully
//! labeled `FactSource::SampleData`, exercising every Fabric Studio state.
//! No real customer or Microsoft sample names.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use chrono::{DateTime, Duration, Utc};

use crate::definition::{RawDefinition, RawPart};
use crate::drift::{DeltaColumn, DeltaSchema, SqlColumn, SqlSchema};
use crate::jobs::{JobInstance, JobStatus};
use crate::lineage::{DependencyEdge, EdgeKind};
use crate::model::{
    FactSource, FailedWorkspace, Inventory, Item, ItemType, ResourceKey, Workspace,
    environment_from_name,
};

pub struct SampleTable {
    /// The lakehouse (Delta side) item.
    pub lakehouse: ResourceKey,
    pub delta: Option<DeltaSchema>,
    pub sql: Option<SqlSchema>,
}

pub struct SampleTenant {
    pub inventory: Inventory,
    /// Current definitions for items whose definition API is supported.
    pub definitions: Vec<(ResourceKey, RawDefinition)>,
    /// Items whose definition fetch is denied (403) in the sample.
    pub denied_definitions: Vec<ResourceKey>,
    /// Yesterday's view of the Dev workspace for the snapshot diff demo:
    /// items (one since renamed, one since deleted) and their definitions.
    pub yesterday_items: Vec<Item>,
    pub yesterday_definitions: Vec<(ResourceKey, RawDefinition)>,
    pub tables: Vec<SampleTable>,
    pub jobs: Vec<JobInstance>,
    pub declared_edges: Vec<DependencyEdge>,
    /// The Dev → Test → Prod deployment pipeline over the Sales workspaces.
    pub deployment: SampleDeployment,
}

mod envs;
pub use envs::SampleDeployment;

// Workspaces. These IDs are the sample's only copy: `sample_access` and
// `sample/envs.rs` use them from here.
pub(crate) const WS_DEV: &str = "4f1c2a7e-9b3d-4e6a-8c21-5d7f0b9a3e14";
pub(crate) const WS_PROD: &str = "a83e5d10-2c47-4b9f-9e6d-1f0a7c3b5d82";
pub(crate) const WS_RT: &str = "c2d97b4f-6e18-4a3c-b5f0-8e2a9d1c7b63";
pub(crate) const WS_FINANCE: &str = "e7b04c92-3f5a-4d81-a6c9-2b8e1f7d0a35";
pub(crate) const CAPACITY: &str = "0d6a3f81-7c2e-4b59-9a14-e3f8b2c6d047";

// Dev items.
pub(crate) const DEV_BRONZE: &str = "1a2b3c4d-0001-4a1b-8c2d-3e4f5a6b7c01";
pub(crate) const DEV_SILVER: &str = "1a2b3c4d-0002-4a1b-8c2d-3e4f5a6b7c02";
pub(crate) const DEV_GOLD: &str = "1a2b3c4d-0003-4a1b-8c2d-3e4f5a6b7c03";
pub(crate) const DEV_WAREHOUSE: &str = "1a2b3c4d-0004-4a1b-8c2d-3e4f5a6b7c04";
pub(crate) const DEV_GOLD_SQL: &str = "1a2b3c4d-0005-4a1b-8c2d-3e4f5a6b7c05";
pub(crate) const DEV_GOLD_LOAD: &str = "1a2b3c4d-0006-4a1b-8c2d-3e4f5a6b7c06";
pub(crate) const DEV_SILVER_INGEST: &str = "1a2b3c4d-0007-4a1b-8c2d-3e4f5a6b7c07";
pub(crate) const DEV_SILVER_TRANSFORM: &str = "1a2b3c4d-0008-4a1b-8c2d-3e4f5a6b7c08";
pub(crate) const DEV_SALES: &str = "1a2b3c4d-0009-4a1b-8c2d-3e4f5a6b7c09";
pub(crate) const DEV_REPORT: &str = "1a2b3c4d-000a-4a1b-8c2d-3e4f5a6b7c0a";
pub(crate) const DEV_REFLEX: &str = "1a2b3c4d-000b-4a1b-8c2d-3e4f5a6b7c0b";
pub(crate) const DEV_SCRATCH: &str = "1a2b3c4d-000c-4a1b-8c2d-3e4f5a6b7c0c";

// Prod items.
pub(crate) const PROD_GOLD: &str = "9e8d7c6b-0103-4f5e-a4d3-c2b1a0f9e803";
pub(crate) const PROD_GOLD_SQL: &str = "9e8d7c6b-0105-4f5e-a4d3-c2b1a0f9e805";
pub(crate) const PROD_GOLD_LOAD: &str = "9e8d7c6b-0106-4f5e-a4d3-c2b1a0f9e806";
pub(crate) const PROD_SALES: &str = "9e8d7c6b-0109-4f5e-a4d3-c2b1a0f9e809";
pub(crate) const PROD_REPORT: &str = "9e8d7c6b-010a-4f5e-a4d3-c2b1a0f9e80a";

// Realtime items.
pub(crate) const RT_EVENTHOUSE: &str = "5b4a3928-0201-47c6-b5a4-93827160f501";
pub(crate) const RT_KQLDB: &str = "5b4a3928-0202-47c6-b5a4-93827160f502";
pub(crate) const RT_STREAM: &str = "5b4a3928-0203-47c6-b5a4-93827160f503";

const SQL_IDENTITY: &str = "dana@larkspur.example";

fn key(ws: &str, id: &str) -> ResourceKey {
    ResourceKey {
        workspace_id: ws.to_string(),
        item_id: id.to_string(),
    }
}

fn item(ws: &str, id: &str, api_type: &str, name: &str, description: Option<&str>) -> Item {
    Item {
        key: key(ws, id),
        item_type: ItemType::from_api(api_type),
        display_name: name.to_string(),
        description: description.map(str::to_string),
        folder_id: None,
    }
}

fn workspace(id: &str, name: &str, description: &str) -> Workspace {
    Workspace {
        id: id.to_string(),
        display_name: name.to_string(),
        description: Some(description.to_string()),
        capacity_id: Some(CAPACITY.to_string()),
        environment: environment_from_name(name),
    }
}

fn part(path: &str, bytes: &[u8]) -> RawPart {
    RawPart {
        path: path.to_string(),
        payload: STANDARD.encode(bytes),
        payload_type: "InlineBase64".to_string(),
    }
}

fn def(parts: Vec<RawPart>) -> RawDefinition {
    RawDefinition {
        format: None,
        parts,
    }
}

fn platform(item_type: &str, name: &str) -> RawPart {
    let text = format!(
        "{{\n  \"$schema\": \"https://developer.microsoft.com/json-schemas/fabric/gitIntegration/platformProperties/2.0.0/schema.json\",\n  \"metadata\": {{\n    \"type\": \"{item_type}\",\n    \"displayName\": \"{name}\"\n  }},\n  \"config\": {{\n    \"version\": \"2.0\",\n    \"logicalId\": \"00000000-0000-0000-0000-000000000000\"\n  }}\n}}\n"
    );
    part(".platform", text.as_bytes())
}

fn dev_items(report_name: &str) -> Vec<Item> {
    vec![
        item(
            WS_DEV,
            DEV_BRONZE,
            "Lakehouse",
            "BronzeLakehouse",
            Some("Raw order and customer landings"),
        ),
        item(
            WS_DEV,
            DEV_SILVER,
            "Lakehouse",
            "SilverLakehouse",
            Some("Cleaned, conformed tables"),
        ),
        item(
            WS_DEV,
            DEV_GOLD,
            "Lakehouse",
            "GoldLakehouse",
            Some("Reporting-ready tables"),
        ),
        item(WS_DEV, DEV_WAREHOUSE, "Warehouse", "SalesWarehouse", None),
        item(WS_DEV, DEV_GOLD_SQL, "SQLEndpoint", "GoldLakehouse", None),
        item(
            WS_DEV,
            DEV_GOLD_LOAD,
            "DataPipeline",
            "GoldLoad",
            Some("Silver to Gold, hourly"),
        ),
        item(
            WS_DEV,
            DEV_SILVER_INGEST,
            "DataPipeline",
            "SilverIngest",
            None,
        ),
        item(
            WS_DEV,
            DEV_SILVER_TRANSFORM,
            "Notebook",
            "SilverTransform",
            None,
        ),
        item(WS_DEV, DEV_SALES, "SemanticModel", "Sales", None),
        item(WS_DEV, DEV_REPORT, "Report", report_name, None),
        item(
            WS_DEV,
            DEV_REFLEX,
            "Reflex",
            "Stock Alerts",
            Some("Low-stock alerting"),
        ),
    ]
}

fn gold_load_pipeline(yesterday: bool) -> String {
    // Yesterday: no WHERE filter, and source/sink keys in the other order.
    let (query, copy_props) = if yesterday {
        (
            "SELECT OrderId, CustomerId, Total, Region, Tags, OrderTs FROM dbo.orders",
            "\"sink\": { \"type\": \"LakehouseTableSink\", \"table\": \"orders\", \"tableActionOption\": \"Append\" },\n          \"source\": { \"type\": \"LakehouseTableSource\", \"sqlReaderQuery\": \"__QUERY__\" }",
        )
    } else {
        (
            "SELECT OrderId, CustomerId, Total, Region, Tags, OrderTs FROM dbo.orders WHERE OrderTs >= DATEADD(day, -2, SYSUTCDATETIME())",
            "\"source\": { \"type\": \"LakehouseTableSource\", \"sqlReaderQuery\": \"__QUERY__\" },\n          \"sink\": { \"type\": \"LakehouseTableSink\", \"table\": \"orders\", \"tableActionOption\": \"Append\" }",
        )
    };
    let copy_props = copy_props.replace("__QUERY__", query);
    format!(
        r#"{{
  "properties": {{
    "activities": [
      {{
        "name": "Copy orders to Gold",
        "type": "Copy",
        "typeProperties": {{
          {copy_props}
        }},
        "inputs": [
          {{ "referenceName": "SilverLakehouse", "type": "Lakehouse", "artifactId": "{DEV_SILVER}", "workspaceId": "{WS_DEV}" }}
        ],
        "outputs": [
          {{ "referenceName": "GoldLakehouse", "type": "Lakehouse", "artifactId": "{DEV_GOLD}", "workspaceId": "{WS_DEV}" }}
        ]
      }}
    ]
  }}
}}
"#
    )
}

fn silver_ingest_pipeline() -> String {
    format!(
        r#"{{
  "properties": {{
    "activities": [
      {{
        "name": "Land raw orders",
        "type": "Copy",
        "typeProperties": {{
          "source": {{ "type": "LakehouseTableSource", "table": "raw_orders" }},
          "sink": {{ "type": "LakehouseTableSink", "table": "orders" }}
        }},
        "inputs": [
          {{ "referenceName": "BronzeLakehouse", "type": "Lakehouse", "artifactId": "{DEV_BRONZE}", "workspaceId": "{WS_DEV}" }}
        ]
      }},
      {{
        "name": "Copy store returns",
        "type": "Copy",
        "typeProperties": {{
          "source": {{
            "type": "SqlServerSource",
            "datasetSettings": {{
              "type": "SqlServerTable",
              "typeProperties": {{ "schema": "dbo", "table": "StoreReturns" }},
              "externalReferences": {{ "connection": "{conn}" }}
            }}
          }},
          "sink": {{ "type": "LakehouseTableSink", "table": "raw_returns" }}
        }}
      }}
    ]
  }}
}}
"#,
        conn = crate::sample_access::CONN_STORE_SQL
    )
}

fn notebook() -> String {
    format!(
        r#"# Fabric notebook source

# METADATA ********************

# META {{
# META   "kernel_info": {{ "name": "synapse_pyspark" }},
# META   "dependencies": {{
# META     "lakehouse": {{
# META       "default_lakehouse": "{DEV_SILVER}",
# META       "default_lakehouse_name": "SilverLakehouse",
# META       "default_lakehouse_workspace_id": "{WS_DEV}",
# META       "known_lakehouses": [
# META         {{ "id": "{DEV_BRONZE}" }},
# META         {{ "id": "{DEV_SILVER}" }}
# META       ]
# META     }}
# META   }}
# META }}

# CELL ********************

raw = spark.read.table("BronzeLakehouse.raw_customers")
clean = raw.dropDuplicates(["CustomerId"]).withColumnRenamed("email", "Email")
clean.write.mode("overwrite").saveAsTable("customers")
"#
    )
}

fn sales_model(yesterday: bool) -> RawDefinition {
    let measure = if yesterday {
        "SUM(Sales[Total])"
    } else {
        "CALCULATE(SUM(Sales[Total]), Sales[Region] <> \"TEST\")"
    };
    let tmdl = format!(
        "table Sales\n\n\tmeasure 'Total Revenue' = {measure}\n\t\tformatString: $#,0.00\n\n\tcolumn OrderId\n\t\tdataType: int64\n\t\tsourceColumn: OrderId\n\n\tcolumn Total\n\t\tdataType: decimal\n\t\tsourceColumn: Total\n\n\tcolumn Region\n\t\tdataType: string\n\t\tsourceColumn: Region\n\n\tpartition Sales = entity\n\t\tmode: directLake\n\t\tsource\n\t\t\tentityName: orders\n\t\t\texpressionSource: DatabaseQuery\n"
    );
    let expressions = format!(
        "expression DatabaseQuery =\n\t\tlet\n\t\t\tdatabase = Sql.Database(\"larkspur-dev.datawarehouse.fabric.example\", \"{DEV_GOLD_SQL}\")\n\t\tin\n\t\t\tdatabase\n"
    );
    def(vec![
        part(
            "definition.pbism",
            b"{\n  \"version\": \"4.0\",\n  \"settings\": {}\n}\n",
        ),
        part("definition/tables/Sales.tmdl", tmdl.as_bytes()),
        part("definition/expressions.tmdl", expressions.as_bytes()),
        platform("SemanticModel", "Sales"),
    ])
}

fn report(name: &str) -> RawDefinition {
    let pbir = format!(
        "{{\n  \"version\": \"4.0\",\n  \"datasetReference\": {{\n    \"byConnection\": {{\n      \"connectionString\": \"semanticmodelid={DEV_SALES}\"\n    }}\n  }}\n}}\n"
    );
    // PNG signature + IHDR start: exercises binary part handling.
    let png: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x10, 0x00, 0x00, 0x00, 0x10, 0x08, 0x06, 0x00, 0x00, 0x00,
    ];
    def(vec![
        part("definition.pbir", pbir.as_bytes()),
        part(
            "report.json",
            b"{\n  \"config\": \"{}\",\n  \"sections\": [ { \"displayName\": \"Revenue by day\", \"visualContainers\": [\n    { \"config\": \"{\\\"name\\\":\\\"revenue_by_region\\\",\\\"singleVisual\\\":{\\\"visualType\\\":\\\"clusteredBarChart\\\",\\\"prototypeQuery\\\":{\\\"From\\\":[{\\\"Name\\\":\\\"s\\\",\\\"Entity\\\":\\\"Sales\\\"}],\\\"Select\\\":[{\\\"Column\\\":{\\\"Expression\\\":{\\\"SourceRef\\\":{\\\"Source\\\":\\\"s\\\"}},\\\"Property\\\":\\\"Region\\\"}},{\\\"Measure\\\":{\\\"Expression\\\":{\\\"SourceRef\\\":{\\\"Source\\\":\\\"s\\\"}},\\\"Property\\\":\\\"Total Revenue\\\"}}]}}}\" }\n  ] } ]\n}\n",
        ),
        part("StaticResources/RegisteredResources/logo.png", png),
        // Deliberately hostile path; must be rejected on decode/export.
        part("../../evil.json", b"{ \"owned\": true }\n"),
        platform("Report", name),
    ])
}

fn pipeline_def(json: &str, name: &str) -> RawDefinition {
    def(vec![
        part("pipeline-content.json", json.as_bytes()),
        platform("DataPipeline", name),
    ])
}

fn notebook_def(text: &str, name: &str) -> RawDefinition {
    def(vec![
        part("notebook-content.py", text.as_bytes()),
        platform("Notebook", name),
    ])
}

fn col(name: &str, data_type: &str) -> DeltaColumn {
    DeltaColumn {
        name: name.to_string(),
        data_type: data_type.to_string(),
    }
}

fn sql_col(name: &str, data_type: &str) -> SqlColumn {
    SqlColumn {
        name: name.to_string(),
        data_type: data_type.to_string(),
    }
}

fn sql_schema(table: &str, observed_at: DateTime<Utc>, columns: Vec<SqlColumn>) -> SqlSchema {
    SqlSchema {
        schema: "dbo".to_string(),
        table: table.to_string(),
        observed_at,
        table_modified_at: None,
        identity: Some(SQL_IDENTITY.to_string()),
        columns,
    }
}

fn delta(
    table: &str,
    version: u64,
    committed_at: DateTime<Utc>,
    columns: Vec<DeltaColumn>,
) -> DeltaSchema {
    DeltaSchema {
        table: table.to_string(),
        version,
        committed_at,
        columns,
    }
}

/// One current job run of the sample: `start_min` and `end_min` are minutes
/// before now; `failure` is `(code, message)`.
struct JobRow {
    /// Two hex digits that make the run and root activity IDs unique.
    n: &'static str,
    ws: &'static str,
    item: &'static str,
    job_type: &'static str,
    invoke: &'static str,
    status: JobStatus,
    start_min: Option<i64>,
    end_min: Option<i64>,
    failure: Option<(&'static str, &'static str)>,
}

fn jobs(now: DateTime<Utc>) -> Vec<JobInstance> {
    use JobStatus::*;
    const REGION: (&str, &str) = (
        "UserError",
        "Copy activity 'Copy orders to Gold' failed: schema mismatch on column 'Region': the sink table GoldLakehouse.orders has no column 'Region'.",
    );
    const SPARK: (&str, &str) = (
        "SparkSessionTimeout",
        "Spark session did not start within 20 minutes.",
    );
    let row = |n, ws, item, job_type, invoke, status, start_min, end_min, failure| JobRow {
        n,
        ws,
        item,
        job_type,
        invoke,
        status,
        start_min,
        end_min,
        failure,
    };
    let rows = vec![
        row(
            "01",
            WS_DEV,
            DEV_GOLD_LOAD,
            "Pipeline",
            "Scheduled",
            Failed,
            Some(46),
            Some(40),
            Some(REGION),
        ),
        row(
            "02",
            WS_DEV,
            DEV_GOLD_LOAD,
            "Pipeline",
            "Scheduled",
            Completed,
            Some(108),
            Some(101),
            None,
        ),
        row(
            "03",
            WS_DEV,
            DEV_GOLD_LOAD,
            "Pipeline",
            "Scheduled",
            Completed,
            Some(168),
            Some(162),
            None,
        ),
        row(
            "04",
            WS_DEV,
            DEV_GOLD_LOAD,
            "Pipeline",
            "Manual",
            Cancelled,
            Some(300),
            Some(297),
            None,
        ),
        row(
            "05",
            WS_DEV,
            DEV_SILVER_INGEST,
            "Pipeline",
            "Scheduled",
            InProgress,
            Some(12),
            None,
            None,
        ),
        row(
            "06",
            WS_DEV,
            DEV_SILVER_INGEST,
            "Pipeline",
            "Scheduled",
            Completed,
            Some(72),
            Some(61),
            None,
        ),
        row(
            "07",
            WS_DEV,
            DEV_SILVER_INGEST,
            "Pipeline",
            "Scheduled",
            Completed,
            Some(720),
            Some(707),
            None,
        ),
        row(
            "08",
            WS_DEV,
            DEV_SILVER_TRANSFORM,
            "RunNotebook",
            "Manual",
            Completed,
            Some(95),
            Some(83),
            None,
        ),
        row(
            "09",
            WS_DEV,
            DEV_SILVER_TRANSFORM,
            "RunNotebook",
            "Scheduled",
            NotStarted,
            None,
            None,
            None,
        ),
        row(
            "0a",
            WS_DEV,
            DEV_SILVER_TRANSFORM,
            "RunNotebook",
            "Scheduled",
            Failed,
            Some(1380),
            Some(1360),
            Some(SPARK),
        ),
        row(
            "0b",
            WS_DEV,
            DEV_GOLD,
            "TableMaintenance",
            "Manual",
            Completed,
            Some(600),
            Some(592),
            None,
        ),
        row(
            "0c",
            WS_DEV,
            DEV_SILVER,
            "TableMaintenance",
            "Scheduled",
            Unknown("Throttled".to_string()),
            Some(30),
            None,
            None,
        ),
        row(
            "0d",
            WS_PROD,
            PROD_GOLD_LOAD,
            "Pipeline",
            "Scheduled",
            Completed,
            Some(55),
            Some(47),
            None,
        ),
        row(
            "0e",
            WS_PROD,
            PROD_GOLD_LOAD,
            "Pipeline",
            "Scheduled",
            Completed,
            Some(1415),
            Some(1406),
            None,
        ),
    ];
    rows.into_iter()
        .map(|r| JobInstance {
            id: format!("b1f000{n}-3c2d-4e5f-8a9b-0c1d2e3f4a{n}", n = r.n),
            item: key(r.ws, r.item),
            job_type: r.job_type.to_string(),
            invoke_type: r.invoke.to_string(),
            status: r.status,
            failure_code: r.failure.map(|f| f.0.to_string()),
            failure_message: r.failure.map(|f| f.1.to_string()),
            root_activity_id: Some(format!("7d0a00{n}-91e2-4c3b-a8d7-6f5e4d3c2b{n}", n = r.n)),
            start: r.start_min.map(|m| now - Duration::minutes(m)),
            end: r.end_min.map(|m| now - Duration::minutes(m)),
        })
        .collect()
}

fn edge(
    from: ResourceKey,
    to: ResourceKey,
    kind: EdgeKind,
    evidence: &str,
    at: DateTime<Utc>,
) -> DependencyEdge {
    DependencyEdge {
        from,
        to,
        kind,
        evidence: evidence.to_string(),
        observed_at: at,
    }
}

/// The Dev lakehouses' OneLake `_delta_log` folders for Table health (see
/// [`crate::sample_delta`]). Prod's lakehouse has none, so it shows the
/// no-tables state.
pub fn sample_lakehouse_stores(
    now: DateTime<Utc>,
) -> Vec<(ResourceKey, crate::delta_log::MemoryLogStore)> {
    crate::sample_delta::sample_lakehouse_logs(
        now,
        key(WS_DEV, DEV_GOLD),
        key(WS_DEV, DEV_SILVER),
        key(WS_DEV, DEV_BRONZE),
    )
}

/// One sample lakehouse's `_delta_log` folders, building only that one:
/// the same store [`sample_lakehouse_stores`] pairs with `key`. `None` for
/// an item with no sample tables (Prod's lakehouse, anything that is not a
/// lakehouse).
pub fn sample_lakehouse_store(
    now: DateTime<Utc>,
    key: &ResourceKey,
) -> Option<crate::delta_log::MemoryLogStore> {
    use crate::sample_delta::{bronze_lakehouse, gold_lakehouse, silver_lakehouse};
    match (key.workspace_id.as_str(), key.item_id.as_str()) {
        (WS_DEV, DEV_GOLD) => Some(gold_lakehouse(now)),
        (WS_DEV, DEV_SILVER) => Some(silver_lakehouse(now)),
        (WS_DEV, DEV_BRONZE) => Some(bronze_lakehouse(now)),
        _ => None,
    }
}

/// Every item of the sample inventory, in listing order.
pub(crate) fn sample_items() -> Vec<Item> {
    let mut items = dev_items("Daily Revenue");
    items.extend([
        item(
            WS_PROD,
            PROD_GOLD,
            "Lakehouse",
            "GoldLakehouse",
            Some("Reporting-ready tables"),
        ),
        item(WS_PROD, PROD_GOLD_SQL, "SQLEndpoint", "GoldLakehouse", None),
        item(
            WS_PROD,
            PROD_GOLD_LOAD,
            "DataPipeline",
            "GoldLoad",
            Some("Silver to Gold, hourly"),
        ),
        item(WS_PROD, PROD_SALES, "SemanticModel", "Sales", None),
        item(WS_PROD, PROD_REPORT, "Report", "Daily Revenue", None),
        item(WS_RT, RT_EVENTHOUSE, "Eventhouse", "ClickEvents", None),
        item(WS_RT, RT_KQLDB, "KQLDatabase", "ClickEventsDB", None),
        item(
            WS_RT,
            RT_STREAM,
            "Eventstream",
            "ClickStream",
            Some("Storefront clicks to ClickEventsDB"),
        ),
    ]);
    items.extend(envs::test_items());
    items.push(envs::prod_orphan());
    items
}

/// The sample's workspaces and items alone: what [`sample_tenant`] returns
/// as `inventory`, without building definitions, tables, jobs or the
/// deployment pipeline.
pub fn sample_inventory(now: DateTime<Utc>) -> Inventory {
    let workspaces = vec![
        workspace(
            WS_DEV,
            "Larkspur Sales [Dev]",
            "Sales analytics, development",
        ),
        envs::test_workspace(),
        workspace(
            WS_PROD,
            "Larkspur Sales [Prod]",
            "Sales analytics, production",
        ),
        workspace(WS_RT, "Larkspur Realtime", "Storefront click events"),
    ];
    Inventory {
        workspaces,
        items: sample_items(),
        failed_workspaces: vec![FailedWorkspace {
            id: WS_FINANCE.to_string(),
            name: "Larkspur Finance".to_string(),
            reason: "Forbidden: InsufficientPrivileges: the signed-in identity is not a member of this workspace.".to_string(),
            kind: crate::model::ListingFailure::NoAccess,
            code: Some("HTTP 403".to_string()),
            request_id: Some("sample-request-0403".to_string()),
        }],
        complete: false,
        source: FactSource::SampleData,
        observed_at: now,
    }
}

pub fn sample_tenant(now: DateTime<Utc>) -> SampleTenant {
    let inventory = sample_inventory(now);

    let notebook_text = notebook();
    let mut definitions = vec![
        (
            key(WS_DEV, DEV_GOLD_LOAD),
            pipeline_def(&gold_load_pipeline(false), "GoldLoad"),
        ),
        (
            key(WS_DEV, DEV_SILVER_INGEST),
            pipeline_def(&silver_ingest_pipeline(), "SilverIngest"),
        ),
        (
            key(WS_DEV, DEV_SILVER_TRANSFORM),
            notebook_def(&notebook_text, "SilverTransform"),
        ),
        (key(WS_DEV, DEV_SALES), sales_model(false)),
        (key(WS_DEV, DEV_REPORT), report("Daily Revenue")),
    ];
    definitions.extend(envs::definitions());

    // Yesterday: report had its old name and ScratchTests still existed.
    let mut yesterday_items = dev_items("Revenue Daily");
    yesterday_items.push(item(WS_DEV, DEV_SCRATCH, "Notebook", "ScratchTests", None));
    let scratch = "# Fabric notebook source\n\n# CELL ********************\n\nspark.sql(\"SELECT COUNT(*) FROM orders\").show()\n";
    let yesterday_definitions = vec![
        (
            key(WS_DEV, DEV_GOLD_LOAD),
            pipeline_def(&gold_load_pipeline(true), "GoldLoad"),
        ),
        (
            key(WS_DEV, DEV_SILVER_INGEST),
            pipeline_def(&silver_ingest_pipeline(), "SilverIngest"),
        ),
        (
            key(WS_DEV, DEV_SILVER_TRANSFORM),
            notebook_def(&notebook_text, "SilverTransform"),
        ),
        (key(WS_DEV, DEV_SALES), sales_model(true)),
        (key(WS_DEV, DEV_REPORT), report("Revenue Daily")),
        (
            key(WS_DEV, DEV_SCRATCH),
            notebook_def(scratch, "ScratchTests"),
        ),
    ];

    let tables = vec![
        // Region missing in SQL (sync-delay candidate); Tags unsupported.
        SampleTable {
            lakehouse: key(WS_DEV, DEV_GOLD),
            delta: Some(delta(
                "orders",
                124,
                now - Duration::minutes(20),
                vec![
                    col("OrderId", "long"),
                    col("CustomerId", "long"),
                    col("Total", "decimal(18,2)"),
                    col("Region", "string"),
                    col("Tags", "array<string>"),
                    col("OrderTs", "timestamp"),
                ],
            )),
            sql: Some(sql_schema(
                "orders",
                now - Duration::minutes(45),
                vec![
                    sql_col("OrderId", "bigint"),
                    sql_col("CustomerId", "bigint"),
                    sql_col("Total", "decimal(18,2)"),
                    sql_col("OrderTs", "datetime2(6)"),
                ],
            )),
        },
        // Casing difference and a type difference.
        SampleTable {
            lakehouse: key(WS_DEV, DEV_SILVER),
            delta: Some(delta(
                "customers",
                37,
                now - Duration::hours(3),
                vec![
                    col("CustomerId", "long"),
                    col("Email", "string"),
                    col("LoyaltyTier", "int"),
                ],
            )),
            sql: Some(sql_schema(
                "customers",
                now - Duration::minutes(10),
                vec![
                    sql_col("CustomerId", "bigint"),
                    sql_col("email", "varchar(8000)"),
                    sql_col("LoyaltyTier", "varchar(8000)"),
                ],
            )),
        },
        // In sync.
        SampleTable {
            lakehouse: key(WS_DEV, DEV_GOLD),
            delta: Some(delta(
                "daily_revenue",
                58,
                now - Duration::hours(2),
                vec![
                    col("Day", "date"),
                    col("Region", "string"),
                    col("Revenue", "decimal(18,2)"),
                ],
            )),
            sql: Some(sql_schema(
                "daily_revenue",
                now - Duration::minutes(15),
                vec![
                    sql_col("Day", "date"),
                    sql_col("Region", "varchar(8000)"),
                    sql_col("Revenue", "decimal(18,2)"),
                ],
            )),
        },
    ];

    let declared_edges = vec![
        edge(
            key(WS_DEV, DEV_SALES),
            key(WS_DEV, DEV_REPORT),
            EdgeKind::Declared,
            "definition.pbir datasetReference",
            now,
        ),
        edge(
            key(WS_DEV, DEV_GOLD_SQL),
            key(WS_DEV, DEV_SALES),
            EdgeKind::Declared,
            "definition/expressions.tmdl Sql.Database source",
            now,
        ),
        edge(
            key(WS_RT, RT_STREAM),
            key(WS_RT, RT_KQLDB),
            EdgeKind::Declared,
            "Eventstream destination",
            now,
        ),
        edge(
            key(WS_DEV, DEV_GOLD_LOAD),
            key(WS_DEV, DEV_GOLD),
            EdgeKind::ObservedExecution,
            "Job run b1f00002-3c2d-4e5f-8a9b-0c1d2e3f4a02 wrote GoldLakehouse.orders",
            now - Duration::minutes(101),
        ),
        // Deliberate 2-node cycle: two lakehouses with shortcuts into each
        // other. SilverLakehouse reads Bronze's landing table through a
        // shortcut; BronzeLakehouse reads Silver's ingest watermark back.
        edge(
            key(WS_DEV, DEV_BRONZE),
            key(WS_DEV, DEV_SILVER),
            EdgeKind::ShortcutTarget,
            "Shortcut Tables/orders_landing",
            now,
        ),
        edge(
            key(WS_DEV, DEV_SILVER),
            key(WS_DEV, DEV_BRONZE),
            EdgeKind::ShortcutTarget,
            "Shortcut Files/ingest_state",
            now,
        ),
    ];

    SampleTenant {
        inventory,
        definitions,
        denied_definitions: vec![key(WS_PROD, PROD_SALES)],
        yesterday_items,
        yesterday_definitions,
        tables,
        jobs: jobs(now),
        declared_edges,
        deployment: envs::deployment(now),
    }
}

/// The sample tenant's endpoint for `key`, covering every lookup state: a
/// ready warehouse and SQL endpoint, a lakehouse still provisioning, one
/// whose provisioning failed, one the identity may not read (403), one
/// throttled, and Kusto query URIs. `None` for items without an endpoint.
/// The addresses are synthetic and the app never connects to them: a
/// connection is only ever made in live mode. They sit under Fabric's own
/// domains, unlike the `.example` hosts inside sample definitions, because
/// a ready endpoint must pass the trusted-host check every endpoint passes
/// (`endpoint::is_trusted_sql_host`); Fabric generates the names under those
/// domains itself, so nobody else can claim one.
pub fn sample_endpoint(
    key: &ResourceKey,
) -> Option<Result<crate::endpoint::EndpointLookup, crate::rest::ApiError>> {
    use crate::endpoint::{EndpointLookup, FABRIC_SQL_PORT, KustoEndpoint, SqlEndpoint};
    use crate::rest::ApiError;
    const DEV_HOST: &str = "larkspur-sales-dev-sample.datawarehouse.fabric.microsoft.com";
    const RT_URI: &str = "https://trd-larkspur-sample.z0.kusto.fabric.microsoft.com";
    const TEST_HOST: &str = "larkspur-sales-test-sample.datawarehouse.fabric.microsoft.com";
    let sql_at = |host: &str, database: &str, endpoint_id: Option<&str>| {
        Ok(EndpointLookup::Sql(SqlEndpoint {
            host: host.to_string(),
            port: FABRIC_SQL_PORT,
            database: database.to_string(),
            endpoint_id: endpoint_id.map(str::to_string),
        }))
    };
    let sql = |database: &str, endpoint_id: Option<&str>| sql_at(DEV_HOST, database, endpoint_id);
    let kusto = |database: Option<&str>| {
        Ok(EndpointLookup::Kusto(KustoEndpoint {
            query_uri: RT_URI.to_string(),
            database: database.map(str::to_string),
        }))
    };
    Some(match (key.workspace_id.as_str(), key.item_id.as_str()) {
        (WS_DEV, DEV_WAREHOUSE) => sql("SalesWarehouse", None),
        (WS_DEV, DEV_GOLD) | (WS_DEV, DEV_GOLD_SQL) => sql("GoldLakehouse", Some(DEV_GOLD_SQL)),
        (WS_DEV, DEV_SILVER) => Ok(EndpointLookup::Provisioning),
        (WS_DEV, DEV_BRONZE) => Ok(EndpointLookup::ProvisioningFailed),
        (WS_PROD, PROD_GOLD) => Err(ApiError::Forbidden {
            message: "InsufficientPrivileges: the signed-in identity cannot read this lakehouse's properties.".to_string(),
            request_id: Some("sample-request-0403-endpoint".to_string()),
        }),
        (WS_PROD, PROD_GOLD_SQL) => Err(ApiError::Throttled {
            retry_after_secs: Some(30),
            message: "Too many requests".to_string(),
        }),
        // The Test stage of the deployment pipeline sample: ready endpoints.
        (envs::WS_TEST, envs::TEST_SILVER) => sql_at(TEST_HOST, "SilverLakehouse", None),
        (envs::WS_TEST, envs::TEST_GOLD) | (envs::WS_TEST, envs::TEST_GOLD_SQL) => {
            sql_at(TEST_HOST, "GoldLakehouse", Some(envs::TEST_GOLD_SQL))
        }
        (WS_RT, RT_EVENTHOUSE) => kusto(None),
        (WS_RT, RT_KQLDB) => kusto(Some("ClickEventsDB")),
        _ => return None,
    })
}

// ---- run history and schedules ------------------------------------------

/// Prod GoldLakehouse's run history is refused in the sample, so a
/// cross-workspace load shows a per-workspace failure.
pub const SAMPLE_RUNS_DENIED: (&str, &str) = (WS_PROD, PROD_GOLD);

/// One run kept on this computer in the sample: `days_ago` days before now,
/// `minutes` long.
struct StoredRow {
    n: &'static str,
    ws: &'static str,
    item: &'static str,
    job_type: &'static str,
    status: &'static str,
    days_ago: i64,
    minutes: i64,
    failure: Option<(&'static str, &'static str)>,
}

/// Local run history as if this computer had kept runs since 38 days ago:
/// the tenant's current runs (returned by Fabric now), older runs Fabric no
/// longer lists (past its window), and one recent run Fabric stopped
/// listing.
pub fn sample_run_history(now: DateTime<Utc>) -> crate::run_history::RunHistory {
    use crate::run_history::{RunHistory, StoredRun};
    const CAPACITY_FULL: (&str, &str) = (
        "CapacityLimitExceeded",
        "The capacity is out of resources. Retry the run later.",
    );
    let inventory = sample_inventory(now);
    let names = |k: &ResourceKey| {
        (
            inventory.item(k).map(|i| i.display_name.clone()),
            inventory
                .workspace(&k.workspace_id)
                .map(|w| w.display_name.clone()),
        )
    };
    let row = |n, ws, item, job_type, status, days_ago, minutes, failure| StoredRow {
        n,
        ws,
        item,
        job_type,
        status,
        days_ago,
        minutes,
        failure,
    };
    let rows = [
        row(
            "01",
            WS_PROD,
            PROD_GOLD_LOAD,
            "Pipeline",
            "Completed",
            32,
            9,
            None,
        ),
        row(
            "02",
            WS_PROD,
            PROD_GOLD_LOAD,
            "Pipeline",
            "Completed",
            33,
            8,
            None,
        ),
        row(
            "03",
            WS_PROD,
            PROD_GOLD_LOAD,
            "Pipeline",
            "Failed",
            36,
            4,
            Some(CAPACITY_FULL),
        ),
        row(
            "04",
            WS_PROD,
            PROD_GOLD_LOAD,
            "Pipeline",
            "Completed",
            37,
            9,
            None,
        ),
        row(
            "05",
            WS_DEV,
            DEV_GOLD_LOAD,
            "Pipeline",
            "Completed",
            35,
            7,
            None,
        ),
        row(
            "06",
            WS_DEV,
            DEV_SILVER_TRANSFORM,
            "RunNotebook",
            "Completed",
            34,
            12,
            None,
        ),
        // Recent, but Fabric no longer lists it: only on this computer.
        row(
            "07",
            WS_DEV,
            DEV_SILVER_INGEST,
            "Pipeline",
            "Completed",
            4,
            11,
            None,
        ),
    ];
    let runs = rows
        .iter()
        .map(|r| {
            let start = now - Duration::days(r.days_ago) - Duration::minutes(r.minutes);
            let item = key(r.ws, r.item);
            let (item_name, workspace_name) = names(&item);
            StoredRun {
                id: format!("c2a000{n}-5e4d-4c3b-9a8f-7e6d5c4b3a{n}", n = r.n),
                item,
                item_name,
                workspace_name,
                job_type: r.job_type.to_string(),
                invoke_type: "Scheduled".to_string(),
                status: r.status.to_string(),
                failure_code: r.failure.map(|f| f.0.to_string()),
                failure_message: r.failure.map(|f| f.1.to_string()),
                root_activity_id: Some(format!("8e1b00{n}-a2f3-4d5c-b6e7-f8091a2b3c{n}", n = r.n)),
                start: Some(start),
                end: Some(start + Duration::minutes(r.minutes)),
                first_seen: start + Duration::hours(1),
                last_seen: start + Duration::days(1),
            }
        })
        .collect();
    let mut history = RunHistory {
        since: Some(now - Duration::days(38)),
        runs,
        item_loaded: Default::default(),
    };
    let current = jobs(now);
    let mut loaded: Vec<ResourceKey> = current.iter().map(|j| j.item.clone()).collect();
    loaded.sort();
    loaded.dedup();
    history.merge(&current, &loaded, names, now);
    history
}

/// The outcome of a load across every sample workspace: Prod's
/// GoldLakehouse refuses its history and Larkspur Finance could not be
/// listed at all. Used for both runs and schedules.
pub fn sample_load_outcomes() -> Vec<crate::run_history::WorkspaceOutcome> {
    use crate::run_history::{ItemFailure, WorkspaceOutcome};
    let base = |ws: &str, items: usize| WorkspaceOutcome {
        workspace_id: ws.to_string(),
        items,
        loaded: items,
        partial: 0,
        failed: Vec::new(),
        not_started: 0,
        not_listed: false,
    };
    let mut prod = base(WS_PROD, 2);
    prod.loaded = 1;
    prod.failed.push(ItemFailure {
        key: key(SAMPLE_RUNS_DENIED.0, SAMPLE_RUNS_DENIED.1),
        kind: crate::model::ListingFailure::NoAccess,
        message: "Forbidden: InsufficientPrivileges: the identity cannot read this item's jobs."
            .to_string(),
    });
    let mut finance = base(WS_FINANCE, 0);
    finance.not_listed = true;
    vec![base(WS_DEV, 6), prod, base(WS_RT, 0), finance]
}

/// Item schedules across the sample: interval, daily, weekly and monthly,
/// enabled and disabled, in UTC and in other time zones, plus one type
/// SQLLY does not know.
pub fn sample_schedules(now: DateTime<Utc>) -> Vec<crate::schedules::ItemSchedule> {
    use crate::schedules::{ItemSchedule, MonthlyOccurrence, ScheduleConfig};
    use chrono::{NaiveTime, Weekday};
    let day = |d: i64| {
        (now + Duration::days(d))
            .date_naive()
            .and_time(NaiveTime::MIN)
    };
    let hm = |h: u32, m: u32| NaiveTime::from_hms_opt(h, m, 0).unwrap_or(NaiveTime::MIN);
    let schedule = |n: &str,
                    item: ResourceKey,
                    job_type: &str,
                    enabled: bool,
                    config: ScheduleConfig,
                    tz: &str,
                    end_days: i64| ItemSchedule {
        id: format!("d5c000{n}-7b6a-4958-8f7e-6d5c4b3a29{n}"),
        item,
        job_type: job_type.to_string(),
        enabled,
        created: Some(now - Duration::days(120)),
        config,
        start: Some(day(-90)),
        end: Some(day(end_days)),
        time_zone: Some(tz.to_string()),
    };
    vec![
        schedule(
            "01",
            key(WS_DEV, DEV_GOLD_LOAD),
            "Pipeline",
            true,
            ScheduleConfig::Interval { minutes: 60 },
            "UTC",
            1460,
        ),
        schedule(
            "02",
            key(WS_DEV, DEV_SILVER_INGEST),
            "Pipeline",
            true,
            ScheduleConfig::Daily {
                times: vec![hm(6, 0), hm(18, 0)],
            },
            "W. Europe Standard Time",
            1460,
        ),
        schedule(
            "03",
            key(WS_DEV, DEV_SILVER_TRANSFORM),
            "RunNotebook",
            false,
            ScheduleConfig::Weekly {
                weekdays: vec![Weekday::Mon, Weekday::Thu],
                times: vec![hm(7, 30)],
            },
            "Pacific Standard Time",
            1460,
        ),
        schedule(
            "04",
            key(WS_DEV, DEV_SILVER),
            "TableMaintenance",
            true,
            ScheduleConfig::Monthly {
                recurrence: 1,
                occurrence: MonthlyOccurrence::OrdinalWeekday {
                    week: 1,
                    weekday: Weekday::Sun,
                },
                times: vec![hm(3, 0)],
            },
            "UTC",
            1460,
        ),
        schedule(
            "05",
            key(WS_DEV, DEV_GOLD),
            "TableMaintenance",
            true,
            ScheduleConfig::Other {
                raw_type: "Yearly".to_string(),
            },
            "UTC",
            1460,
        ),
        schedule(
            "06",
            key(WS_PROD, PROD_GOLD_LOAD),
            "Pipeline",
            true,
            ScheduleConfig::Weekly {
                weekdays: vec![
                    Weekday::Mon,
                    Weekday::Tue,
                    Weekday::Wed,
                    Weekday::Thu,
                    Weekday::Fri,
                ],
                times: vec![hm(5, 0)],
            },
            "Tokyo Standard Time",
            30,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use chrono::TimeZone;

    use super::*;
    use crate::model::Environment;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 7, 15, 30, 0).unwrap()
    }

    #[test]
    fn deterministic_for_same_now() {
        let a = sample_tenant(now());
        let b = sample_tenant(now());
        assert_eq!(a.inventory, b.inventory);
        assert_eq!(a.definitions, b.definitions);
        assert_eq!(a.yesterday_items, b.yesterday_items);
        assert_eq!(a.yesterday_definitions, b.yesterday_definitions);
        assert_eq!(a.jobs, b.jobs);
        assert_eq!(a.declared_edges, b.declared_edges);
        assert!(!a.inventory.complete);
        assert_eq!(a.inventory.source, FactSource::SampleData);
    }

    #[test]
    fn every_part_payload_decodes() {
        let t = sample_tenant(now());
        for (_, d) in t.definitions.iter().chain(&t.yesterday_definitions) {
            for p in &d.parts {
                assert_eq!(p.payload_type, "InlineBase64");
                let bytes = STANDARD.decode(&p.payload).unwrap();
                if p.path.ends_with(".json") || p.path == ".platform" || p.path.ends_with(".pbir") {
                    assert!(
                        serde_json::from_slice::<serde_json::Value>(&bytes).is_ok(),
                        "{}",
                        p.path
                    );
                }
            }
        }
    }

    #[test]
    fn ids_are_unique_lowercase_guids() {
        let t = sample_tenant(now());
        let mut ids = HashSet::new();
        let all = t
            .inventory
            .workspaces
            .iter()
            .map(|w| w.id.as_str())
            .chain(t.inventory.items.iter().map(|i| i.key.item_id.as_str()))
            .chain(t.jobs.iter().map(|j| j.id.as_str()))
            .chain([DEV_SCRATCH, WS_FINANCE]);
        for id in all {
            assert!(ids.insert(id), "duplicate id {id}");
            assert_eq!(id.len(), 36, "{id}");
            assert!(
                id.chars()
                    .all(|c| c == '-' || c.is_ascii_digit() || ('a'..='f').contains(&c))
            );
        }
    }

    #[test]
    fn referenced_keys_exist() {
        let t = sample_tenant(now());
        let inv = &t.inventory;
        let refs = t
            .declared_edges
            .iter()
            .flat_map(|e| [&e.from, &e.to])
            .chain(t.jobs.iter().map(|j| &j.item))
            .chain(t.tables.iter().map(|s| &s.lakehouse))
            .chain(t.definitions.iter().map(|(k, _)| k))
            .chain(&t.denied_definitions);
        for k in refs {
            assert!(inv.item(k).is_some(), "missing {k:?}");
        }
        for (k, _) in &t.yesterday_definitions {
            assert!(t.yesterday_items.iter().any(|i| &i.key == k));
        }
        // ScratchTests was deleted since yesterday; the report was renamed.
        let scratch = key(WS_DEV, DEV_SCRATCH);
        assert!(inv.item(&scratch).is_none());
        assert!(t.yesterday_items.iter().any(|i| i.key == scratch));
        assert_eq!(
            inv.item(&key(WS_DEV, DEV_REPORT)).unwrap().display_name,
            "Daily Revenue"
        );
    }

    #[test]
    fn shortcuts_join_lakehouses_and_form_the_sample_cycle() {
        let t = sample_tenant(now());
        let shortcuts: Vec<&DependencyEdge> = t
            .declared_edges
            .iter()
            .filter(|e| e.kind == EdgeKind::ShortcutTarget)
            .collect();
        assert!(!shortcuts.is_empty());
        for e in &shortcuts {
            for k in [&e.from, &e.to] {
                assert_eq!(
                    t.inventory.item(k).unwrap().item_type,
                    ItemType::Lakehouse,
                    "a OneLake shortcut joins lakehouses: {e:?}"
                );
            }
        }
        let mut graph = crate::lineage::LineageGraph::new();
        for e in t.declared_edges {
            graph.add_edge(e);
        }
        assert_eq!(
            graph.cycles(),
            vec![vec![key(WS_DEV, DEV_BRONZE), key(WS_DEV, DEV_SILVER)]]
        );
    }

    /// The graph the app builds for the sample: the hand-written edges plus
    /// what the sample definitions declare and name.
    fn sample_lineage(t: &SampleTenant) -> crate::lineage::LineageGraph {
        let decoded: Vec<_> = t
            .definitions
            .iter()
            .map(|(k, raw)| {
                (
                    k.clone(),
                    crate::definition::decode_definition(raw, 1 << 20),
                )
            })
            .collect();
        let defs: Vec<_> = decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let mut graph = crate::lineage::LineageGraph::new();
        for e in t.declared_edges.clone() {
            graph.add_edge(e);
        }
        graph.declare_from_definitions(&t.inventory.items, &defs, now());
        graph.infer_from_definitions(&t.inventory.items, &defs, now());
        graph
    }

    #[test]
    fn the_only_cycle_in_the_sample_lineage_is_the_deliberate_one() {
        let t = sample_tenant(now());
        assert_eq!(
            sample_lineage(&t).cycles(),
            vec![vec![key(WS_DEV, DEV_BRONZE), key(WS_DEV, DEV_SILVER)]],
            "a pipeline's output must not also read as its input"
        );
    }

    #[test]
    fn sample_pipelines_declare_what_they_read_and_write_the_right_way_round() {
        let t = sample_tenant(now());
        let decoded: Vec<_> = t
            .definitions
            .iter()
            .map(|(k, raw)| {
                (
                    k.clone(),
                    crate::definition::decode_definition(raw, 1 << 20),
                )
            })
            .collect();
        let defs: Vec<_> = decoded.iter().map(|(k, d)| (k.clone(), d)).collect();
        let declared = crate::evidence::declared_edges(&t.inventory.items, &defs, now());
        let has = |from: ResourceKey, to: ResourceKey| {
            declared
                .iter()
                .any(|e| e.kind == EdgeKind::Declared && e.from == from && e.to == to)
        };
        let (silver, gold) = (key(WS_DEV, DEV_SILVER), key(WS_DEV, DEV_GOLD));
        let load = key(WS_DEV, DEV_GOLD_LOAD);
        assert!(has(silver, load.clone()), "GoldLoad reads Silver");
        assert!(has(load.clone(), gold.clone()), "GoldLoad writes Gold");
        assert!(!has(gold, load), "Gold is not upstream of GoldLoad");
        let prod_load = key(WS_PROD, PROD_GOLD_LOAD);
        assert!(has(key(WS_DEV, DEV_BRONZE), prod_load.clone()));
        assert!(has(prod_load.clone(), key(WS_PROD, PROD_GOLD)));
        assert!(!has(key(WS_PROD, PROD_GOLD), prod_load));
    }

    #[test]
    fn narrower_constructors_return_the_same_data_as_the_whole_sample() {
        let now = now();
        assert_eq!(sample_inventory(now), sample_tenant(now).inventory);
        assert_eq!(sample_inventory(now).items, sample_items());
        let all = sample_lakehouse_stores(now);
        assert_eq!(all.len(), 3);
        for (k, store) in &all {
            let one = sample_lakehouse_store(now, k).expect("a store per sample lakehouse");
            assert_eq!(format!("{one:?}"), format!("{store:?}"), "{k:?}");
        }
        assert!(sample_lakehouse_store(now, &key(WS_PROD, PROD_GOLD)).is_none());
        assert!(sample_lakehouse_store(now, &key(WS_DEV, DEV_REPORT)).is_none());
    }

    #[test]
    fn sample_ids_are_declared_once() {
        // `sample_access` and `sample/envs.rs` use these constants, so every
        // key they hold names an item or workspace of this inventory.
        let inv = sample_inventory(now());
        let access = crate::sample_access::sample_access(now(), true);
        for lh in &access.onelake {
            assert!(inv.item(&lh.item).is_some(), "{}", lh.item_name);
        }
        let known: HashSet<&str> = inv
            .workspaces
            .iter()
            .map(|w| w.id.as_str())
            .chain(inv.failed_workspaces.iter().map(|f| f.id.as_str()))
            .collect();
        for w in &access.workspaces {
            assert!(
                known.contains(w.workspace_id.as_str()),
                "{}",
                w.workspace_name
            );
        }
    }

    #[test]
    fn workspace_labels_and_unknown_type() {
        let t = sample_tenant(now());
        let envs: Vec<_> = t
            .inventory
            .workspaces
            .iter()
            .map(|w| w.environment.map(|l| l.environment))
            .collect();
        assert_eq!(
            envs,
            vec![
                Some(Environment::Dev),
                Some(Environment::Test),
                Some(Environment::Prod),
                None
            ]
        );
        assert!(
            t.inventory
                .items
                .iter()
                .any(|i| i.item_type == ItemType::Other("Reflex".into()))
        );
    }

    #[test]
    fn sample_history_keeps_old_local_and_current_runs_of_two_workspaces() {
        use crate::run_history::RunOrigin;
        let now = now();
        let h = sample_run_history(now);
        assert_eq!(h.since, Some(now - Duration::days(38)));
        let beyond_fabric = h
            .runs
            .iter()
            .filter(|r| r.when() < now - Duration::days(30))
            .count();
        assert!(beyond_fabric >= 4, "older runs than Fabric's window");
        let local_recent: Vec<_> = h
            .runs
            .iter()
            .filter(|r| {
                h.origin(r) == RunOrigin::LocalHistory && r.when() > now - Duration::days(30)
            })
            .collect();
        assert_eq!(
            local_recent.len(),
            1,
            "one recent run only on this computer"
        );
        let workspaces: std::collections::BTreeSet<&str> = h
            .runs
            .iter()
            .filter(|r| h.origin(r) == RunOrigin::Fabric)
            .map(|r| r.item.workspace_id.as_str())
            .collect();
        assert_eq!(workspaces.len(), 2);
        assert_eq!(
            h.runs.len(),
            sample_tenant(now).jobs.len() + 7,
            "every current run is merged once"
        );
        assert!(h.runs.iter().all(|r| r.item_name.is_some()));
    }

    #[test]
    fn sample_schedules_cover_every_kind_and_resolve() {
        use crate::schedules::{NextRuns, ScheduleConfig, next_runs};
        let now = now();
        let t = sample_tenant(now);
        let s = sample_schedules(now);
        assert!(s.iter().all(|x| t.inventory.item(&x.item).is_some()));
        assert!(
            s.iter()
                .any(|x| matches!(x.config, ScheduleConfig::Interval { .. }))
        );
        assert!(
            s.iter()
                .any(|x| matches!(x.config, ScheduleConfig::Daily { .. }))
        );
        assert!(
            s.iter()
                .any(|x| matches!(x.config, ScheduleConfig::Weekly { .. }))
        );
        assert!(
            s.iter()
                .any(|x| matches!(x.config, ScheduleConfig::Other { .. }))
        );
        assert!(s.iter().any(|x| !x.enabled));
        let zones: std::collections::BTreeSet<_> =
            s.iter().filter_map(|x| x.time_zone.clone()).collect();
        assert!(zones.len() >= 3, "{zones:?}");
        for x in &s {
            match next_runs(x, now, 3) {
                NextRuns::At(times) => assert!(times.iter().all(|at| *at > now)),
                NextRuns::Disabled => assert!(!x.enabled),
                NextRuns::NotComputed => {
                    assert!(matches!(x.config, ScheduleConfig::Other { .. }))
                }
                other => panic!("{} computed {other:?}", x.id),
            }
        }
        let outcomes = sample_load_outcomes();
        assert!(outcomes.iter().any(|o| !o.failed.is_empty()));
        assert!(outcomes.iter().any(|o| o.not_listed));
    }
}
