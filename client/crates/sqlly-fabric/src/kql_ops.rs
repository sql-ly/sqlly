//! Eventhouse & KQL Operations Workbench: diagnostic query tabs, KQL database
//! definition parsing (materialized views, update policies, streaming
//! ingestion), Larkspur sample data, and JSON/Markdown/CSV exports.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::definition::{DecodedDefinition, PartKind};
use crate::export::{csv_field, csv_notice, md_cell};
use crate::model::FactSource;

/// Health and configuration summary of one KQL materialized view.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaterializedViewInfo {
    pub name: String,
    pub source_table: String,
    pub is_enabled: bool,
    pub is_healthy: bool,
    pub lookback: Option<String>,
    pub materialized_to_age_seconds: Option<u64>,
    pub query: Option<String>,
}

/// Update policy declared on a target KQL table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdatePolicyInfo {
    pub target_table: String,
    pub source_table: String,
    pub query: String,
    pub is_enabled: bool,
    pub is_transactional: bool,
    pub propagate_ingestion_properties: bool,
}

/// Streaming ingestion latency percentiles for one table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamingLatencyMetric {
    pub table_name: String,
    pub p50_ms: u64,
    pub p95_ms: u64,
    pub p99_ms: u64,
    pub events_per_minute: u64,
}

/// Aggregated 24-hour ingestion failure summary for one `(table, error_code)`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IngestionFailureSummary {
    pub table_name: String,
    pub failure_kind: String,
    pub error_code: String,
    pub count_24h: u64,
    pub last_failed_at: String,
    pub originates_from_update_policy: bool,
    pub sample_details: String,
}

/// Consolidated operations overview for a Fabric Eventhouse / KQL database.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventhouseOpsOverview {
    pub eventhouse_name: String,
    pub database_name: String,
    pub source: FactSource,
    pub streaming_ingestion_enabled: Option<bool>,
    pub materialized_views: Vec<MaterializedViewInfo>,
    pub update_policies: Vec<UpdatePolicyInfo>,
    pub streaming_latency: Vec<StreamingLatencyMetric>,
    pub ingestion_failures: Vec<IngestionFailureSummary>,
    pub notes: Vec<String>,
}

impl EventhouseOpsOverview {
    pub fn unhealthy_materialized_views(&self) -> usize {
        self.materialized_views
            .iter()
            .filter(|mv| !mv.is_healthy || !mv.is_enabled)
            .count()
    }

    pub fn total_failures_24h(&self) -> u64 {
        self.ingestion_failures.iter().map(|f| f.count_24h).sum()
    }
}

/// A one-click KQL diagnostic tab ready to open in a KQL query editor.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KqlDiagnosticTab {
    pub id: String,
    pub title: String,
    pub description: String,
    pub kql: String,
}

/// Quotes a KQL database identifier safely for `.show database ...` commands.
fn quote_kql_identifier(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .filter(|c| !c.is_control() && *c != '\'' && *c != '"' && *c != ';' && *c != '\n')
        .collect();
    if cleaned.is_empty() {
        return "['database']".to_string();
    }
    if cleaned
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && cleaned
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
    {
        cleaned
    } else {
        format!("['{cleaned}']")
    }
}

/// Returns the standard one-click KQL diagnostic tabs for an Eventhouse / KQL
/// database.
pub fn diagnostic_tabs(database_name: &str) -> Vec<KqlDiagnosticTab> {
    let db = quote_kql_identifier(database_name);
    vec![
        KqlDiagnosticTab {
            id: "materialized-views-health".to_string(),
            title: "Materialized Views Health".to_string(),
            description: "Inspect materialized view health, lag, and last run status.".to_string(),
            kql: "// Materialized Views health and lag\n\
                  .show materialized-views\n\
                  | project Name, SourceTable, IsEnabled, IsHealthy, MaterializedTo, Lookback, LastRunResult\n\
                  | sort by IsHealthy asc, Name asc\n"
                .to_string(),
        },
        KqlDiagnosticTab {
            id: "update-policies".to_string(),
            title: "Update Policies".to_string(),
            description: "List active table update policies across the KQL database.".to_string(),
            kql: "// Update policies across all tables\n\
                  .show table * policy update\n\
                  | project EntityName, Policy\n\
                  | sort by EntityName asc\n"
                .to_string(),
        },
        KqlDiagnosticTab {
            id: "streaming-ingestion-latency".to_string(),
            title: "Streaming Ingestion Latency".to_string(),
            description: "Inspect recent KQL commands, queries, and streaming ingestion timing."
                .to_string(),
            kql: "// Streaming ingestion and recent command latency (last 24h)\n\
                  .show commands-and-queries\n\
                  | where StartedOn > ago(24h)\n\
                  | summarize Count = count(), P50 = percentile(Duration, 50), P95 = percentile(Duration, 95), P99 = percentile(Duration, 99) by CommandType, State\n\
                  | sort by P95 desc\n"
                .to_string(),
        },
        KqlDiagnosticTab {
            id: "ingestion-failures".to_string(),
            title: "Ingestion Failures".to_string(),
            description: "Summarize ingestion failures over the last 24 hours by table and error."
                .to_string(),
            kql: "// Ingestion failures over the last 24 hours\n\
                  .show ingestion failures\n\
                  | where FailedOn > ago(24h)\n\
                  | summarize FailureCount = count(), LastFailedOn = max(FailedOn), SampleDetails = take_any(Details) by Table, FailureKind, ErrorCode, OriginatesFromUpdatePolicy\n\
                  | sort by FailureCount desc\n"
                .to_string(),
        },
        KqlDiagnosticTab {
            id: "table-extents-hot-cache".to_string(),
            title: "Table Extents & Hot Cache".to_string(),
            description: "Inspect extent counts, row counts, and storage footprint per table."
                .to_string(),
            kql: format!(
                "// Table extents and storage footprint for {db}\n\
                 .show database {db} extents\n\
                 | summarize ExtentCount = count(), TotalRowCount = sum(RowCount), OriginalSizeMB = round(sum(OriginalSize) / 1048576.0, 2), ExtentSizeMB = round(sum(ExtentSize) / 1048576.0, 2) by TableName\n\
                 | sort by ExtentSizeMB desc\n"
            ),
        },
        KqlDiagnosticTab {
            id: "database-schema".to_string(),
            title: "Database Schema".to_string(),
            description: "Inspect tables, columns, functions, and entity schema for the database."
                .to_string(),
            kql: format!(
                "// Database schema for {db}\n\
                 .show database {db} schema\n\
                 | project TableName, ColumnName, ColumnType, Folder, DocString\n\
                 | sort by TableName asc, ColumnName asc\n"
            ),
        },
    ]
}

/// Parses an Eventhouse / KQLDatabase [`DecodedDefinition`] to extract declared
/// materialized views, update policies, and streaming ingestion settings.
pub fn parse_kql_database_definition(def: &DecodedDefinition) -> EventhouseOpsOverview {
    let mut overview = EventhouseOpsOverview {
        eventhouse_name: String::new(),
        database_name: String::new(),
        source: FactSource::FabricRest,
        streaming_ingestion_enabled: None,
        materialized_views: Vec::new(),
        update_policies: Vec::new(),
        streaming_latency: Vec::new(),
        ingestion_failures: Vec::new(),
        notes: Vec::new(),
    };

    let mv_re = Regex::new(
        r"(?is)\.create(?:-or-alter)?\s+materialized-view\s+(?:with\s*\((?:[^()]|\([^()]*\))*\)\s+)?([A-Za-z_][A-Za-z0-9_]*)\s+on\s+table\s+([A-Za-z_][A-Za-z0-9_]*)\s*\{([^}]*)\}",
    )
    .expect("valid materialized-view regex");
    let up_re = Regex::new(
        r"(?is)\.alter(?:-merge)?\s+table\s+([A-Za-z_][A-Za-z0-9_]*)\s+policy\s+update\s+@'([^']*)'",
    )
    .expect("valid update-policy regex");
    let stream_re = Regex::new(
        r"(?is)\.alter(?:-merge)?\s+(?:database|table)\s+\S+\s+policy\s+streamingingestion\s+(enable|disable)",
    )
    .expect("valid streaming-ingestion regex");

    for part in &def.parts {
        let Some(text) = part.text.as_deref() else {
            continue;
        };

        if (part.kind == PartKind::Json || part.path.ends_with(".json"))
            && let Ok(val) = serde_json::from_str::<Value>(text)
        {
            parse_json_part(&val, &mut overview);
        }

        if matches!(part.kind, PartKind::Kql | PartKind::Text)
            || part.path.ends_with(".kql")
            || part.path.ends_with(".csl")
        {
            for cap in mv_re.captures_iter(text) {
                let name = cap[1].to_string();
                let source_table = cap[2].to_string();
                let query = cap[3].trim().to_string();
                if !overview
                    .materialized_views
                    .iter()
                    .any(|mv| mv.name.eq_ignore_ascii_case(&name))
                {
                    overview.materialized_views.push(MaterializedViewInfo {
                        name,
                        source_table,
                        is_enabled: true,
                        is_healthy: true,
                        lookback: extract_lookback_from_match(
                            cap.get(0).map_or("", |m| m.as_str()),
                        ),
                        materialized_to_age_seconds: None,
                        query: (!query.is_empty()).then_some(query),
                    });
                }
            }

            for cap in up_re.captures_iter(text) {
                let target_table = cap[1].to_string();
                let payload = &cap[2];
                if let Ok(arr) = serde_json::from_str::<Vec<Value>>(payload) {
                    for entry in arr {
                        if let Some(policy) = parse_update_policy_json(&target_table, &entry) {
                            overview.update_policies.push(policy);
                        }
                    }
                }
            }

            for cap in stream_re.captures_iter(text) {
                let enabled = cap[1].eq_ignore_ascii_case("enable");
                overview.streaming_ingestion_enabled = Some(enabled);
            }
        }
    }

    if overview.database_name.is_empty() {
        overview.database_name = "KQLDatabase".to_string();
    }
    if overview.eventhouse_name.is_empty() {
        overview.eventhouse_name = "Eventhouse".to_string();
    }
    overview
}

fn extract_lookback_from_match(snippet: &str) -> Option<String> {
    let re = Regex::new(r"(?i)lookback\s*=\s*timespan\(([^)]+)\)").ok()?;
    re.captures(snippet).map(|c| c[1].trim().to_string())
}

fn parse_json_part(val: &Value, overview: &mut EventhouseOpsOverview) {
    if let Some(name) = val
        .get("databaseName")
        .or_else(|| val.get("name"))
        .and_then(Value::as_str)
        && overview.database_name.is_empty()
    {
        overview.database_name = name.to_string();
    }
    if let Some(eh) = val.get("eventhouseName").and_then(Value::as_str)
        && overview.eventhouse_name.is_empty()
    {
        overview.eventhouse_name = eh.to_string();
    }
    if let Some(enabled) = val
        .get("streamingIngestion")
        .and_then(|s| s.get("enabled").or_else(|| s.get("isEnabled")))
        .and_then(Value::as_bool)
        .or_else(|| {
            val.get("streamingIngestionEnabled")
                .and_then(Value::as_bool)
        })
    {
        overview.streaming_ingestion_enabled = Some(enabled);
    }

    if let Some(mvs) = val.get("materializedViews").and_then(Value::as_array) {
        for mv in mvs {
            let Some(name) = mv.get("name").and_then(Value::as_str) else {
                continue;
            };
            let source_table = mv
                .get("sourceTable")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            let is_enabled = mv.get("isEnabled").and_then(Value::as_bool).unwrap_or(true);
            let is_healthy = mv.get("isHealthy").and_then(Value::as_bool).unwrap_or(true);
            let lookback = mv
                .get("lookback")
                .and_then(Value::as_str)
                .map(str::to_string);
            let query = mv.get("query").and_then(Value::as_str).map(str::to_string);
            if !overview
                .materialized_views
                .iter()
                .any(|existing| existing.name.eq_ignore_ascii_case(name))
            {
                overview.materialized_views.push(MaterializedViewInfo {
                    name: name.to_string(),
                    source_table,
                    is_enabled,
                    is_healthy,
                    lookback,
                    materialized_to_age_seconds: None,
                    query,
                });
            }
        }
    }

    if let Some(policies) = val.get("updatePolicies").and_then(Value::as_array) {
        for entry in policies {
            let target = entry
                .get("targetTable")
                .or_else(|| entry.get("TargetTable"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if let Some(policy) = parse_update_policy_json(target, entry) {
                overview.update_policies.push(policy);
            }
        }
    }
}

fn parse_update_policy_json(target_table: &str, entry: &Value) -> Option<UpdatePolicyInfo> {
    let source = entry
        .get("Source")
        .or_else(|| entry.get("source"))
        .or_else(|| entry.get("sourceTable"))
        .and_then(Value::as_str)?;
    let query = entry
        .get("Query")
        .or_else(|| entry.get("query"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let is_enabled = entry
        .get("IsEnabled")
        .or_else(|| entry.get("isEnabled"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let is_transactional = entry
        .get("IsTransactional")
        .or_else(|| entry.get("isTransactional"))
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let propagate_ingestion_properties = entry
        .get("PropagateIngestionProperties")
        .or_else(|| entry.get("propagateIngestionProperties"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(UpdatePolicyInfo {
        target_table: target_table.to_string(),
        source_table: source.to_string(),
        query,
        is_enabled,
        is_transactional,
        propagate_ingestion_properties,
    })
}

/// Deterministic sample Eventhouse operations snapshot for the Larkspur
/// Outfitters tenant (`FactSource::SampleData`).
pub fn sample_eventhouse_ops() -> EventhouseOpsOverview {
    EventhouseOpsOverview {
        eventhouse_name: "larkspur_telemetry_eh".to_string(),
        database_name: "store_events_db".to_string(),
        source: FactSource::SampleData,
        streaming_ingestion_enabled: Some(true),
        materialized_views: vec![
            MaterializedViewInfo {
                name: "mv_checkout_hourly".to_string(),
                source_table: "raw_pos_events".to_string(),
                is_enabled: true,
                is_healthy: true,
                lookback: Some("1d".to_string()),
                materialized_to_age_seconds: Some(45),
                query: Some(
                    "raw_pos_events | summarize Orders = count(), Revenue = sum(Amount) by StoreId, bin(EventTime, 1h)"
                        .to_string(),
                ),
            },
            MaterializedViewInfo {
                name: "mv_inventory_latest".to_string(),
                source_table: "raw_inventory_scans".to_string(),
                is_enabled: true,
                is_healthy: false,
                lookback: Some("7d".to_string()),
                materialized_to_age_seconds: Some(2180),
                query: Some(
                    "raw_inventory_scans | summarize arg_max(ScannedAt, OnHandQty) by StoreId, Sku"
                        .to_string(),
                ),
            },
        ],
        update_policies: vec![UpdatePolicyInfo {
            target_table: "parsed_pos_events".to_string(),
            source_table: "raw_pos_events".to_string(),
            query: "ParsePosEvents()".to_string(),
            is_enabled: true,
            is_transactional: true,
            propagate_ingestion_properties: true,
        }],
        streaming_latency: vec![
            StreamingLatencyMetric {
                table_name: "raw_pos_events".to_string(),
                p50_ms: 420,
                p95_ms: 1_150,
                p99_ms: 2_340,
                events_per_minute: 14_200,
            },
            StreamingLatencyMetric {
                table_name: "raw_inventory_scans".to_string(),
                p50_ms: 680,
                p95_ms: 3_420,
                p99_ms: 6_890,
                events_per_minute: 4_850,
            },
        ],
        ingestion_failures: vec![IngestionFailureSummary {
            table_name: "parsed_pos_events".to_string(),
            failure_kind: "Permanent".to_string(),
            error_code: "BadRequest_MappingReferenceWasNotFound".to_string(),
            count_24h: 12,
            last_failed_at: "2026-04-12T18:14:00Z".to_string(),
            originates_from_update_policy: true,
            sample_details: "Update policy ParsePosEvents() encountered malformed JSON payload."
                .to_string(),
        }],
        notes: vec![
            "mv_inventory_latest is lagging behind raw_inventory_scans (36m).".to_string(),
        ],
    }
}

/// Exports an [`EventhouseOpsOverview`] as pretty-printed JSON.
pub fn kql_ops_to_json(overview: &EventhouseOpsOverview) -> String {
    let val = json!({
        "eventhouseName": overview.eventhouse_name,
        "databaseName": overview.database_name,
        "source": overview.source,
        "streamingIngestionEnabled": overview.streaming_ingestion_enabled,
        "unhealthyMaterializedViews": overview.unhealthy_materialized_views(),
        "totalFailures24h": overview.total_failures_24h(),
        "materializedViews": overview.materialized_views,
        "updatePolicies": overview.update_policies,
        "streamingLatency": overview.streaming_latency,
        "ingestionFailures": overview.ingestion_failures,
        "notes": overview.notes,
    });
    serde_json::to_string_pretty(&val).unwrap_or_else(|_| "{}".to_string())
}

/// Exports an [`EventhouseOpsOverview`] as a Markdown report.
pub fn kql_ops_to_markdown(overview: &EventhouseOpsOverview) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Eventhouse Operations: {} / {}\n\n",
        md_cell(&overview.eventhouse_name),
        md_cell(&overview.database_name)
    ));
    let streaming = match overview.streaming_ingestion_enabled {
        Some(true) => "enabled",
        Some(false) => "disabled",
        None => "unknown",
    };
    out.push_str(&format!(
        "- **Streaming ingestion**: {streaming}\n\
         - **Materialized views**: {} ({} unhealthy/disabled)\n\
         - **Update policies**: {}\n\
         - **Ingestion failures (24h)**: {}\n\n",
        overview.materialized_views.len(),
        overview.unhealthy_materialized_views(),
        overview.update_policies.len(),
        overview.total_failures_24h(),
    ));

    out.push_str("## Materialized Views\n\n");
    out.push_str("| Name | Source Table | Enabled | Healthy | Lookback | Lag (s) |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for mv in &overview.materialized_views {
        let lag = mv
            .materialized_to_age_seconds
            .map(|s| s.to_string())
            .unwrap_or_else(|| "-".to_string());
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            md_cell(&mv.name),
            md_cell(&mv.source_table),
            mv.is_enabled,
            mv.is_healthy,
            md_cell(mv.lookback.as_deref().unwrap_or("-")),
            lag
        ));
    }

    out.push_str("\n## Update Policies\n\n");
    out.push_str("| Target Table | Source Table | Enabled | Transactional | Query |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for up in &overview.update_policies {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            md_cell(&up.target_table),
            md_cell(&up.source_table),
            up.is_enabled,
            up.is_transactional,
            md_cell(&up.query)
        ));
    }

    out.push_str("\n## Streaming Latency\n\n");
    out.push_str("| Table | p50 (ms) | p95 (ms) | p99 (ms) | Events/min |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for m in &overview.streaming_latency {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} |\n",
            md_cell(&m.table_name),
            m.p50_ms,
            m.p95_ms,
            m.p99_ms,
            m.events_per_minute
        ));
    }

    out.push_str("\n## Ingestion Failures (24h)\n\n");
    out.push_str("| Table | Kind | Error Code | Count | Update Policy | Last Failed |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- |\n");
    for f in &overview.ingestion_failures {
        out.push_str(&format!(
            "| {} | {} | {} | {} | {} | {} |\n",
            md_cell(&f.table_name),
            md_cell(&f.failure_kind),
            md_cell(&f.error_code),
            f.count_24h,
            f.originates_from_update_policy,
            md_cell(&f.last_failed_at)
        ));
    }

    out
}

/// Exports an [`EventhouseOpsOverview`] as formula-safe RFC 4180 CSV with CRLF
/// line endings.
pub fn kql_ops_to_csv(overview: &EventhouseOpsOverview) -> String {
    let mut out = csv_notice(&format!(
        "Eventhouse ops for {} / {}; {} materialized views, {} update policies, {} failures (24h)",
        overview.eventhouse_name,
        overview.database_name,
        overview.materialized_views.len(),
        overview.update_policies.len(),
        overview.total_failures_24h()
    ));
    out.push_str(
        "section,name,source_or_target,status,metric_primary,metric_secondary,details\r\n",
    );

    for mv in &overview.materialized_views {
        let status = if mv.is_enabled && mv.is_healthy {
            "healthy"
        } else if !mv.is_enabled {
            "disabled"
        } else {
            "unhealthy"
        };
        let lag = mv
            .materialized_to_age_seconds
            .map(|s| format!("{s}s"))
            .unwrap_or_default();
        let row = [
            "materialized_view",
            mv.name.as_str(),
            mv.source_table.as_str(),
            status,
            lag.as_str(),
            mv.lookback.as_deref().unwrap_or(""),
            mv.query.as_deref().unwrap_or(""),
        ];
        out.push_str(
            &row.iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }

    for up in &overview.update_policies {
        let status = if up.is_enabled { "enabled" } else { "disabled" };
        let tx = if up.is_transactional {
            "transactional"
        } else {
            "non_transactional"
        };
        let row = [
            "update_policy",
            up.target_table.as_str(),
            up.source_table.as_str(),
            status,
            tx,
            "",
            up.query.as_str(),
        ];
        out.push_str(
            &row.iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }

    for lat in &overview.streaming_latency {
        let p95 = format!("p95={}ms", lat.p95_ms);
        let epm = format!("{} ep/m", lat.events_per_minute);
        let details = format!("p50={}ms, p99={}ms", lat.p50_ms, lat.p99_ms);
        let row = [
            "streaming_latency",
            lat.table_name.as_str(),
            "",
            "ok",
            p95.as_str(),
            epm.as_str(),
            details.as_str(),
        ];
        out.push_str(
            &row.iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }

    for f in &overview.ingestion_failures {
        let count = f.count_24h.to_string();
        let row = [
            "ingestion_failure",
            f.table_name.as_str(),
            f.error_code.as_str(),
            f.failure_kind.as_str(),
            count.as_str(),
            f.last_failed_at.as_str(),
            f.sample_details.as_str(),
        ];
        out.push_str(
            &row.iter()
                .map(|c| csv_field(c))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push_str("\r\n");
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::definition::DecodedPart;

    #[test]
    fn diagnostic_tabs_cover_all_six_operations_surfaces() {
        let tabs = diagnostic_tabs("store_events_db");
        assert_eq!(tabs.len(), 6);
        assert!(tabs[0].kql.contains(".show materialized-views"));
        assert!(tabs[1].kql.contains(".show table * policy update"));
        assert!(tabs[2].kql.contains(".show commands-and-queries"));
        assert!(tabs[3].kql.contains(".show ingestion failures"));
        assert!(tabs[3].kql.contains("ago(24h)"));
        assert!(
            tabs[4]
                .kql
                .contains(".show database store_events_db extents")
        );
        assert!(
            tabs[5]
                .kql
                .contains(".show database store_events_db schema")
        );
    }

    #[test]
    fn diagnostic_tabs_quote_special_database_names() {
        let tabs = diagnostic_tabs("sales-events db");
        assert!(tabs[4].kql.contains("['sales-events db']"));
    }

    #[test]
    fn parses_kql_database_definition_kql_and_json_parts() {
        let kql = r#"
.create-or-alter materialized-view with (lookback=timespan(2d)) mv_orders_daily on table raw_orders {
    raw_orders | summarize Total = sum(Amount) by bin(Timestamp, 1d)
}
.alter table parsed_orders policy update @'[{"IsEnabled":true,"Source":"raw_orders","Query":"ParseOrders()","IsTransactional":true,"PropagateIngestionProperties":true}]'
.alter database store_events_db policy streamingingestion enable
"#;
        let json_part = r#"{"databaseName":"store_events_db","eventhouseName":"larkspur_eh"}"#;
        let def = DecodedDefinition {
            format: Some("KQLDatabase".to_string()),
            parts: vec![
                DecodedPart {
                    path: "DatabaseSchema.kql".to_string(),
                    kind: PartKind::Kql,
                    bytes: kql.as_bytes().to_vec(),
                    sha256: String::new(),
                    text: Some(kql.to_string()),
                },
                DecodedPart {
                    path: "DatabaseProperties.json".to_string(),
                    kind: PartKind::Json,
                    bytes: json_part.as_bytes().to_vec(),
                    sha256: String::new(),
                    text: Some(json_part.to_string()),
                },
            ],
            rejected: Vec::new(),
        };

        let overview = parse_kql_database_definition(&def);
        assert_eq!(overview.database_name, "store_events_db");
        assert_eq!(overview.eventhouse_name, "larkspur_eh");
        assert_eq!(overview.streaming_ingestion_enabled, Some(true));
        assert_eq!(overview.materialized_views.len(), 1);
        assert_eq!(overview.materialized_views[0].name, "mv_orders_daily");
        assert_eq!(overview.materialized_views[0].source_table, "raw_orders");
        assert_eq!(
            overview.materialized_views[0].lookback.as_deref(),
            Some("2d")
        );
        assert_eq!(overview.update_policies.len(), 1);
        assert_eq!(overview.update_policies[0].target_table, "parsed_orders");
        assert_eq!(overview.update_policies[0].source_table, "raw_orders");
        assert_eq!(overview.update_policies[0].query, "ParseOrders()");
    }

    #[test]
    fn sample_and_exporters_produce_valid_outputs() {
        let sample = sample_eventhouse_ops();
        assert_eq!(sample.source, FactSource::SampleData);
        assert_eq!(sample.unhealthy_materialized_views(), 1);
        assert_eq!(sample.total_failures_24h(), 12);

        let json_str = kql_ops_to_json(&sample);
        let parsed: Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(parsed["databaseName"], "store_events_db");
        assert_eq!(parsed["totalFailures24h"], 12);

        let md = kql_ops_to_markdown(&sample).replace("\r\n", "\n");
        assert!(md.contains("# Eventhouse Operations:"));
        assert!(md.contains("mv\\_checkout\\_hourly") || md.contains("mv_checkout_hourly"));
        assert!(md.contains("parsed\\_pos\\_events") || md.contains("parsed_pos_events"));

        let csv = kql_ops_to_csv(&sample);
        assert!(csv.contains("materialized_view,mv_checkout_hourly"));
        assert!(csv.contains("ingestion_failure,parsed_pos_events"));
    }
}
