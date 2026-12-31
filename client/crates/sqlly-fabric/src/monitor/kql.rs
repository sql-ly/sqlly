//! Ready-made KQL for the logs Fabric can send elsewhere: a workspace
//! monitoring database, a Log Analytics workspace and Application Insights.

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LogSource {
    /// The read-only KQL database a workspace's monitoring item creates.
    WorkspaceMonitoring,
    /// `PowerBIDatasetsWorkspace` in a Log Analytics workspace.
    LogAnalytics,
    /// `dependencies` in the Application Insights resource of a data agent.
    AppInsights,
}

impl LogSource {
    pub const ALL: [Self; 3] = [
        Self::WorkspaceMonitoring,
        Self::LogAnalytics,
        Self::AppInsights,
    ];

    pub fn docs_url(self) -> &'static str {
        match self {
            Self::WorkspaceMonitoring => {
                "https://learn.microsoft.com/en-us/fabric/fundamentals/workspace-monitoring-overview"
            }
            Self::LogAnalytics => {
                "https://learn.microsoft.com/en-us/power-bi/transform-model/log-analytics/desktop-log-analytics-configure"
            }
            Self::AppInsights => {
                "https://learn.microsoft.com/en-us/fabric/data-science/data-agent-application-insights"
            }
        }
    }
}

/// One ready-made query. `id` is stable; the app shows a translated title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LogQuery {
    pub id: &'static str,
    pub source: LogSource,
    pub table: &'static str,
    /// Returns what users typed or ran, which can hold personal data.
    pub shows_text: bool,
    /// `{hours}` stands for the time range.
    body: &'static str,
}

impl LogQuery {
    pub fn text(&self, hours: u32) -> String {
        self.body
            .replace("{hours}", &hours.clamp(1, 24 * 90).to_string())
    }
}

pub fn find(id: &str) -> Option<&'static LogQuery> {
    LOG_QUERIES.iter().find(|q| q.id == id)
}

pub fn for_source(source: LogSource) -> impl Iterator<Item = &'static LogQuery> {
    LOG_QUERIES.iter().filter(move |q| q.source == source)
}

pub const LOG_QUERIES: &[LogQuery] = &[
    LogQuery {
        id: "warehouse_slow",
        source: LogSource::WorkspaceMonitoring,
        table: "WarehouseExecutions",
        shows_text: false,
        body: "WarehouseExecutions
| where Timestamp > ago({hours}h)
| summarize runs = count(), p50_ms = percentile(DurationMs, 50), p95_ms = percentile(DurationMs, 95),
    cpu_ms = sum(CpuTimeMs)
    by ItemId, OperationName
| order by p95_ms desc
",
    },
    LogQuery {
        id: "warehouse_failures",
        source: LogSource::WorkspaceMonitoring,
        table: "WarehouseExecutions",
        shows_text: false,
        // OperationId is the statement ID in Query Insights.
        body: "WarehouseExecutions
| where Timestamp > ago({hours}h)
| where Status !in~ (\"Succeeded\", \"Success\", \"Completed\")
| project Timestamp, ItemId, OperationName, Status, ResultCode, DurationMs, CpuTimeMs, statement_id = OperationId
| order by Timestamp desc
| take 500
",
    },
    LogQuery {
        id: "model_slow",
        source: LogSource::WorkspaceMonitoring,
        table: "SemanticModelLogs",
        shows_text: false,
        body: "SemanticModelLogs
| where Timestamp > ago({hours}h)
| where OperationName == \"QueryEnd\"
| summarize queries = count(), p50_ms = percentile(DurationMs, 50), p95_ms = percentile(DurationMs, 95),
    cpu_ms = sum(CpuTimeMs)
    by ItemName, ApplicationName
| order by p95_ms desc
",
    },
    LogQuery {
        id: "model_dax",
        source: LogSource::WorkspaceMonitoring,
        table: "SemanticModelLogs",
        shows_text: true,
        body: "SemanticModelLogs
| where Timestamp > ago({hours}h)
| where OperationName == \"QueryEnd\"
| top 100 by DurationMs desc
| project Timestamp, ItemName, DurationMs, CpuTimeMs, Status, ApplicationName, OperationId, EventText
",
    },
    LogQuery {
        id: "mirroring_delay",
        source: LogSource::WorkspaceMonitoring,
        table: "MirroredDatabaseTableExecution",
        shows_text: false,
        body: "MirroredDatabaseTableExecution
| where Timestamp > ago({hours}h)
| where OperationName == \"Replicating\"
| summarize rows_copied = sum(ProcessedRows), bytes_copied = sum(ProcessedBytes),
    worst_delay_s = max(ReplicatorBatchLatency), last_seen = max(Timestamp)
    by ItemName, SourceSchemaName, SourceTableName
| order by worst_delay_s desc
",
    },
    LogQuery {
        id: "mirroring_errors",
        source: LogSource::WorkspaceMonitoring,
        table: "MirroredDatabaseTableExecution",
        shows_text: false,
        body: "MirroredDatabaseTableExecution
| where Timestamp > ago({hours}h)
| where isnotempty(ErrorType) or OperationName == \"FailTable\"
| project Timestamp, ItemName, SourceSchemaName, SourceTableName, OperationName, ErrorType, ErrorMessage
| order by Timestamp desc
| take 500
",
    },
    LogQuery {
        id: "item_jobs",
        source: LogSource::WorkspaceMonitoring,
        table: "ItemJobEventLogs",
        shows_text: false,
        body: "ItemJobEventLogs
| where Timestamp > ago({hours}h)
| top 100 by Timestamp desc
",
    },
    LogQuery {
        id: "la_dax",
        source: LogSource::LogAnalytics,
        table: "PowerBIDatasetsWorkspace",
        shows_text: true,
        body: "PowerBIDatasetsWorkspace
| where TimeGenerated > ago({hours}h)
| where OperationName == \"QueryEnd\"
| top 100 by DurationMs desc
| project TimeGenerated, PowerBIWorkspaceName, ArtifactName, DurationMs, CpuTimeMs, StatusCode, ApplicationName, XmlaRequestId, EventText
",
    },
    LogQuery {
        id: "la_slow",
        source: LogSource::LogAnalytics,
        table: "PowerBIDatasetsWorkspace",
        shows_text: false,
        body: "PowerBIDatasetsWorkspace
| where TimeGenerated > ago({hours}h)
| where OperationName == \"QueryEnd\"
| summarize queries = count(), p50_ms = percentile(DurationMs, 50), p95_ms = percentile(DurationMs, 95),
    cpu_ms = sum(CpuTimeMs)
    by PowerBIWorkspaceName, ArtifactName
| order by p95_ms desc
",
    },
    LogQuery {
        id: "la_refresh",
        source: LogSource::LogAnalytics,
        table: "PowerBIDatasetsWorkspace",
        shows_text: false,
        body: "let logs = PowerBIDatasetsWorkspace | where TimeGenerated > ago({hours}h);
logs
| where OperationName == \"CommandEnd\" and EventText contains \"<Refresh\"
| project TimeGenerated, PowerBIWorkspaceName, ArtifactName, DurationMs, CpuTimeMs, StatusCode, XmlaRequestId
| join kind=leftouter (
    logs
    | where OperationName == \"ExecutionMetrics\"
    | project XmlaRequestId, metrics = parse_json(EventText)
) on XmlaRequestId
| project TimeGenerated, PowerBIWorkspaceName, ArtifactName, DurationMs, CpuTimeMs, StatusCode, metrics
| order by TimeGenerated desc
",
    },
    LogQuery {
        id: "la_throttled",
        source: LogSource::LogAnalytics,
        table: "PowerBIDatasetsWorkspace",
        shows_text: false,
        body: "PowerBIDatasetsWorkspace
| where TimeGenerated > ago({hours}h)
| where OperationName == \"ExecutionMetrics\"
| extend throttled_ms = tolong(parse_json(EventText).capacityThrottlingMs)
| where throttled_ms > 0
| summarize operations = count(), throttled_ms = sum(throttled_ms)
    by PowerBIWorkspaceName, ArtifactName, bin(TimeGenerated, 1h)
| order by TimeGenerated desc
",
    },
    LogQuery {
        id: "agent_activity",
        source: LogSource::AppInsights,
        table: "dependencies",
        shows_text: false,
        body: "// Other applications that use the same resource also appear here.
dependencies
| where timestamp > ago({hours}h)
| summarize calls = count(), failed = countif(success == false), p50_ms = percentile(duration, 50),
    p95_ms = percentile(duration, 95), last_seen = max(timestamp)
    by cloud_RoleName, name
| order by calls desc
",
    },
    LogQuery {
        id: "agent_fields",
        source: LogSource::AppInsights,
        table: "dependencies",
        shows_text: false,
        // Microsoft documents what is sent but not the property names.
        body: "// Lists the properties each kind of record carries, so you can filter by
// agent, data source or conversation.
dependencies
| where timestamp > ago({hours}h)
| mv-expand property = bag_keys(customDimensions) to typeof(string)
| summarize records = count() by name, property
| order by name asc, records desc
",
    },
    LogQuery {
        id: "agent_records",
        source: LogSource::AppInsights,
        table: "dependencies",
        shows_text: true,
        body: "dependencies
| where timestamp > ago({hours}h)
| top 50 by timestamp desc
",
    },
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_unique_and_every_source_has_queries() {
        let mut ids: Vec<_> = LOG_QUERIES.iter().map(|q| q.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), LOG_QUERIES.len());
        for source in LogSource::ALL {
            assert!(for_source(source).count() >= 2);
            assert!(
                source
                    .docs_url()
                    .starts_with("https://learn.microsoft.com/")
            );
        }
    }

    #[test]
    fn every_query_reads_its_table_for_the_range_asked() {
        for q in LOG_QUERIES {
            let text = q.text(48);
            assert!(
                text.contains(q.table) && text.contains("ago(48h)"),
                "{}",
                q.id
            );
            assert!(!text.contains("{hours}"));
        }
        assert!(LOG_QUERIES[0].text(0).contains("ago(1h)"));
    }

    #[test]
    fn a_query_that_returns_text_says_so() {
        for q in LOG_QUERIES {
            let last = q.text(1).trim_end().lines().last().unwrap().to_string();
            assert_eq!(
                q.shows_text,
                last.contains("EventText") || q.id == "agent_records",
                "{}",
                q.id
            );
        }
    }
}
