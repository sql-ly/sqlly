//! Ready-made KQL over the tables a cluster's diagnostic settings fill in a
//! Log Analytics workspace. Column names are from the table reference at
//! <https://learn.microsoft.com/azure/azure-monitor/reference/tables/adxquery>
//! and its siblings.

use super::{ClusterResource, plain};
use crate::text::string_literal;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LogQuery {
    SlowQueries,
    FailedQueries,
    CpuByUser,
    HeavyCommands,
    IngestionFailures,
    BatchSealing,
    RecentChanges,
}

impl LogQuery {
    pub const ALL: [Self; 7] = [
        Self::SlowQueries,
        Self::FailedQueries,
        Self::CpuByUser,
        Self::HeavyCommands,
        Self::IngestionFailures,
        Self::BatchSealing,
        Self::RecentChanges,
    ];

    pub fn table(self) -> &'static str {
        match self {
            Self::SlowQueries | Self::FailedQueries | Self::CpuByUser => "ADXQuery",
            Self::HeavyCommands => "ADXCommand",
            Self::IngestionFailures => "FailedIngestion",
            Self::BatchSealing => "ADXIngestionBatching",
            Self::RecentChanges => "ADXJournal",
        }
    }

    fn body(self) -> &'static str {
        match self {
            Self::SlowQueries => {
                "| extend Duration = totimespan(Duration), TotalCPU = totimespan(TotalCPU)\n\
                 | top 50 by Duration desc\n\
                 | project StartedOn, Duration, TotalCPU, MemoryPeak, User, ApplicationName, DatabaseName, State, Text"
            }
            Self::FailedQueries => {
                "| where isnotempty(FailureReason)\n\
                 | summarize Failures = count(), LastSeen = max(TimeGenerated), Example = take_any(Text) by FailureReason, User, ApplicationName\n\
                 | top 50 by Failures desc"
            }
            Self::CpuByUser => {
                "| extend TotalCPU = totimespan(TotalCPU)\n\
                 | summarize Queries = count(), CPU = sum(TotalCPU), MaxMemory = max(MemoryPeak) by User, ApplicationName\n\
                 | top 50 by CPU desc"
            }
            Self::HeavyCommands => {
                "| extend Duration = totimespan(Duration), TotalCPU = totimespan(TotalCPU)\n\
                 | top 50 by TotalCPU desc\n\
                 | project StartedOn, CommandType, Duration, TotalCPU, User, ApplicationName, DatabaseName, State, FailureReason, Text"
            }
            Self::IngestionFailures => {
                "| summarize Failures = count(), LastSeen = max(FailedOn), Example = take_any(Details) by Database, Table, ErrorCode, FailureStatus\n\
                 | top 50 by Failures desc"
            }
            Self::BatchSealing => {
                "| summarize Batches = count(), AvgSeconds = avg(BatchTimeSeconds), AvgBytes = avg(BatchSizeBytes) by Database, Table, BatchingType\n\
                 | order by Batches desc"
            }
            Self::RecentChanges => {
                "| top 200 by OperationTimestamp desc\n\
                 | project OperationTimestamp, Event, DatabaseName, EntityName, User, Principal, ChangeCommand"
            }
        }
    }
}

/// A Log Analytics workspace, from its resource id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Workspace {
    path: String,
    name: String,
}

impl Workspace {
    pub fn parse(id: &str) -> Option<Self> {
        let id = id.trim().trim_matches('/').to_string();
        let parts: Vec<&str> = id.split('/').collect();
        let [subs, sub, groups, group, providers, provider, kind, name] = parts.as_slice() else {
            return None;
        };
        (subs.eq_ignore_ascii_case("subscriptions")
            && uuid::Uuid::parse_str(sub).is_ok()
            && groups.eq_ignore_ascii_case("resourceGroups")
            && plain(group)
            && providers.eq_ignore_ascii_case("providers")
            && provider.eq_ignore_ascii_case("Microsoft.OperationalInsights")
            && kind.eq_ignore_ascii_case("workspaces")
            && plain(name))
        .then(|| Self {
            path: format!(
                "subscriptions/{sub}/resourcegroups/{group}/providers/microsoft.operationalinsights/workspaces/{name}"
            ),
            name: (*name).to_string(),
        })
    }
}

/// `query` over the last day. With a workspace it can run from the cluster
/// itself; without one it runs in the workspace's own query window. With a
/// cluster it leaves out other clusters that log to the same workspace.
pub fn log_query(
    query: LogQuery,
    workspace: Option<&Workspace>,
    cluster: Option<&ClusterResource>,
) -> String {
    let table = match workspace {
        Some(workspace) => format!(
            "cluster({}).database({}).{}",
            string_literal(&format!("https://ade.loganalytics.io/{}", workspace.path)),
            string_literal(&workspace.name),
            query.table()
        ),
        None => query.table().to_string(),
    };
    let only = cluster
        .map(|c| format!("| where _ResourceId =~ {}\n", string_literal(&c.id())))
        .unwrap_or_default();
    format!(
        "{table}\n| where TimeGenerated > ago(1d)\n{only}{}",
        query.body()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SUB: &str = "a5481ee1-95df-47d0-85d4-dd3f0dfa19bc";

    #[test]
    fn a_workspace_makes_the_query_run_from_the_cluster() {
        let id = format!(
            "/subscriptions/{SUB}/resourceGroups/Rg/providers/Microsoft.OperationalInsights/workspaces/logs"
        );
        let workspace = Workspace::parse(&id).expect("a workspace id");
        let kql = log_query(LogQuery::RecentChanges, Some(&workspace), None);
        assert!(kql.starts_with(&format!(
            "cluster('https://ade.loganalytics.io/subscriptions/{SUB}/resourcegroups/Rg/providers/microsoft.operationalinsights/workspaces/logs').database('logs').ADXJournal\n"
        )), "{kql}");
        assert_eq!(Workspace::parse("logs"), None);
        assert_eq!(Workspace::parse(&id.replace("logs", "x')")), None);
    }

    #[test]
    fn every_query_is_bounded_in_time_and_to_the_cluster() {
        let cluster = ClusterResource {
            subscription: SUB.into(),
            resource_group: "rg".into(),
            name: "adx1".into(),
        };
        for query in LogQuery::ALL {
            let kql = log_query(query, None, Some(&cluster));
            assert!(kql.starts_with(query.table()), "{kql}");
            assert!(kql.contains("ago(1d)"), "{kql}");
            assert!(kql.contains("_ResourceId =~ '/subscriptions/"), "{kql}");
        }
    }
}
