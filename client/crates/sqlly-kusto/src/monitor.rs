//! Azure Monitor logs: what SQLLY can work out without the service.
//!
//! - [`classic`] rewrites classic Application Insights names.
//! - [`refs`] writes queries over several workspaces, apps and clusters.
//! - [`rules`] writes templates for alerts, summaries, search jobs and
//!   exports. Nothing here deploys one.
//!
//! The addresses and the time-span line themselves live in
//! `sqlly_core::kusto_monitor`, because the driver reads them too.

pub mod classic;
pub mod refs;
pub mod rules;

use sqlly_core::kusto_monitor::{
    ArmScope, MonitorAddress, MonitorAddressError, MonitorOptions, MonitorScope,
};
use sqlly_lang::kql::dialect::KqlDialect;

use crate::table::RawTable;

/// How an [`Offer`] reaches the logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    /// The query API with a workspace ID: takes a time span, and reads Basic
    /// and Auxiliary tables.
    WorkspaceQueryApi,
    /// The query API with a resource or application ID: takes a time span.
    /// Azure and the driver refuse Basic and Auxiliary tables on it.
    ResourceQueryApi,
    /// The virtual cluster: joins with other clusters, no time span.
    VirtualCluster,
}

/// One address for the Cluster URI of a connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Offer {
    pub route: Route,
    pub address: String,
}

/// The addresses that reach what `id` names: a workspace or application ID,
/// or an Azure resource ID. `app` says which service a bare GUID belongs to.
pub fn offers(id: &str, app: bool, sentinel: bool) -> Result<Vec<Offer>, MonitorAddressError> {
    let id = id.trim();
    let candidates = if id.starts_with('/') {
        let scope = ArmScope::parse(id)?;
        let path = scope.path();
        let app = scope
            .resource
            .as_ref()
            .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case("microsoft.insights/components"));
        let cluster = if app {
            "ade.applicationinsights.io"
        } else {
            "ade.loganalytics.io"
        };
        let mut found = Vec::new();
        if scope.resource.is_some() {
            found.push((
                Route::ResourceQueryApi,
                format!("https://api.loganalytics.azure.com/v1{path}"),
            ));
        }
        let on_cluster = scope.resource.as_ref().is_none_or(|(kind, _)| {
            app || kind.eq_ignore_ascii_case("microsoft.operationalinsights/workspaces")
        });
        if on_cluster {
            found.push((Route::VirtualCluster, format!("https://{cluster}{path}")));
        }
        found
    } else if app {
        vec![(
            Route::ResourceQueryApi,
            format!("https://api.applicationinsights.io/v1/apps/{id}"),
        )]
    } else {
        vec![(
            Route::WorkspaceQueryApi,
            format!("https://api.loganalytics.azure.com/v1/workspaces/{id}"),
        )]
    };
    candidates
        .into_iter()
        .map(|(route, address)| {
            let url =
                url::Url::parse(&address).map_err(|_| MonitorAddressError::Name(id.to_string()))?;
            let mut read = MonitorAddress::from_url(&url)
                .unwrap_or_else(|| Err(MonitorAddressError::Name(id.to_string())))?;
            // `..` or an empty id leaves only the host.
            if read.scope == MonitorScope::Host {
                return Err(MonitorAddressError::Name(id.to_string()));
            }
            if sentinel && read.dialect() == KqlDialect::LogAnalytics {
                read.chosen_dialect = Some(KqlDialect::Sentinel);
            }
            Ok(Offer {
                route,
                address: read.canonical(),
            })
        })
        .collect()
}

/// `query` with exactly these options above it: option lines it already has
/// are replaced, every other comment stays.
pub fn with_options(query: &str, options: &MonitorOptions) -> String {
    let mut kept = String::new();
    let mut above = true;
    for line in query.split_inclusive('\n') {
        let text = line.trim();
        let comment = text.strip_prefix("//").or_else(|| text.strip_prefix("--"));
        above = above && (text.is_empty() || comment.is_some());
        let option = above
            && comment.is_some_and(|c| {
                let c = c.trim_start().to_ascii_lowercase();
                c.strip_prefix("sqlly")
                    .and_then(|rest| rest.split_once(':'))
                    .is_some_and(|(name, _)| matches!(name.trim(), "timespan" | "endpoint"))
            });
        if !option {
            kept.push_str(line);
        }
    }
    // A blank line would end the statement block the option belongs to.
    format!(
        "{}{}",
        options.lines(),
        kept.trim_start_matches(['\n', '\r'])
    )
}

/// How much data each table took in over the last `days` days. `Usage` is
/// free to query and holds megabytes.
pub fn volume_query(days: u32) -> String {
    format!(
        "Usage\n| where TimeGenerated > ago({days}d)\n| summarize GB = round(sum(Quantity) / 1000, 3), BillableGB = round(sumif(Quantity, IsBillable == true) / 1000, 3) by TableName = DataType\n| order by GB desc"
    )
}

/// One row of [`volume_query`].
#[derive(Debug, Clone, PartialEq)]
pub struct TableVolume {
    pub table: String,
    pub gb: Option<f64>,
    pub billable_gb: Option<f64>,
}

/// Read [`volume_query`]'s answer. A value the service did not give stays
/// `None`; rows without a table name are dropped.
pub fn read_volume(table: &RawTable) -> Vec<TableVolume> {
    (0..table.rows.len())
        .filter_map(|row| {
            Some(TableVolume {
                table: table.text(row, &["TableName"]).filter(|n| !n.is_empty())?,
                gb: table.number(row, &["GB"]),
                billable_gb: table.number(row, &["BillableGB"]),
            })
        })
        .collect()
}

/// What a table's plan means for a query on it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TablePlan {
    Analytics,
    /// Every query is billed by the data in its time span.
    Basic,
    /// As Basic, and slower.
    Auxiliary,
    /// A plan SQLLY does not know, as the service named it.
    Other(String),
}

impl TablePlan {
    pub fn bills_queries(&self) -> bool {
        matches!(self, Self::Basic | Self::Auxiliary)
    }
}

/// One table of the workspace's `Tables - List By Workspace` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableSettings {
    pub table: String,
    pub plan: Option<TablePlan>,
    pub retention_days: Option<i64>,
    pub total_retention_days: Option<i64>,
}

/// Read the management API's list of tables. `None` when it is not one.
pub fn read_table_settings(reply: &serde_json::Value) -> Option<Vec<TableSettings>> {
    let days = |properties: Option<&serde_json::Value>, name: &str| {
        // -1 asks for the workspace's default; it is not a length.
        properties?.get(name)?.as_i64().filter(|days| *days >= 0)
    };
    Some(
        reply
            .get("value")?
            .as_array()?
            .iter()
            .filter_map(|table| {
                let properties = table.get("properties");
                Some(TableSettings {
                    table: table.get("name")?.as_str()?.to_string(),
                    plan: properties
                        .and_then(|p| p.get("plan"))
                        .and_then(serde_json::Value::as_str)
                        .map(|plan| match plan.to_ascii_lowercase().as_str() {
                            "analytics" => TablePlan::Analytics,
                            "basic" => TablePlan::Basic,
                            "auxiliary" => TablePlan::Auxiliary,
                            _ => TablePlan::Other(plan.to_string()),
                        }),
                    retention_days: days(properties, "retentionInDays"),
                    total_retention_days: days(properties, "totalRetentionInDays"),
                })
            })
            .collect(),
    )
}

/// Example queries, over tables Microsoft documents. The time filter is in
/// each query, so they behave the same on every route.
pub mod examples {
    pub const FAILED_REQUESTS: &str = "AppRequests\n| where TimeGenerated > ago(1d) and Success == false\n| summarize Failures = sum(ItemCount) by Name, ResultCode\n| top 20 by Failures desc";
    pub const SLOW_REQUESTS: &str = "AppRequests\n| where TimeGenerated > ago(1d)\n| summarize percentiles(DurationMs, 50, 95, 99) by bin(TimeGenerated, 15m)\n| render timechart";
    pub const EXCEPTIONS: &str = "AppExceptions\n| where TimeGenerated > ago(1d)\n| summarize Count = sum(ItemCount), LastSeen = max(TimeGenerated) by ProblemId, ExceptionType\n| top 20 by Count desc";
    pub const DEPENDENCIES: &str = "AppDependencies\n| where TimeGenerated > ago(1d)\n| summarize Calls = sum(ItemCount), Failed = sumif(ItemCount, Success == false), AvgMs = avg(DurationMs) by DependencyType, Target\n| top 20 by Failed desc";
    pub const HEARTBEAT: &str = "Heartbeat\n| where TimeGenerated > ago(1d)\n| summarize LastSeen = max(TimeGenerated) by Computer\n| where LastSeen < ago(15m)\n| order by LastSeen asc";
    pub const ACTIVITY: &str = "AzureActivity\n| where TimeGenerated > ago(7d) and ActivityStatusValue == 'Failure'\n| summarize Count = count() by OperationNameValue, Caller\n| top 20 by Count desc";
    pub const SIGN_INS: &str = "SigninLogs\n| where TimeGenerated > ago(1d) and ResultType != '0'\n| summarize Failures = count(), Users = dcount(UserPrincipalName) by IPAddress, ResultType\n| top 20 by Failures desc";
    pub const RESOURCES: &str =
        "Resources\n| summarize Count = count() by type, location\n| order by Count desc";
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUID: &str = "11111111-2222-3333-4444-555555555555";

    #[test]
    fn a_resource_id_gives_both_routes() {
        let id = format!(
            "/subscriptions/{GUID}/resourceGroups/rg/providers/Microsoft.OperationalInsights/workspaces/contoso"
        );
        let found = offers(&id, false, true).unwrap();
        assert_eq!(found.len(), 2);
        assert!(
            found[0]
                .address
                .starts_with("https://api.loganalytics.azure.com/v1/subscriptions/")
        );
        assert!(
            found
                .iter()
                .all(|o| o.address.ends_with("contoso?dialect=sentinel"))
        );
        let whole = offers(&format!("/subscriptions/{GUID}"), false, false).unwrap();
        assert_eq!(whole.len(), 1);
        assert_eq!(whole[0].route, Route::VirtualCluster);
        // A virtual machine's logs have an API address but no cluster.
        let vm = format!(
            "/subscriptions/{GUID}/resourceGroups/rg/providers/Microsoft.Compute/virtualMachines/vm"
        );
        assert_eq!(offers(&vm, false, false).unwrap().len(), 1);
    }

    /// The driver sends a query on a Basic or Auxiliary table only below
    /// `/v1/workspaces/`, so no other address may promise it.
    #[test]
    fn only_a_workspace_id_promises_basic_tables() {
        let resource = format!(
            "/subscriptions/{GUID}/resourceGroups/rg/providers/Microsoft.OperationalInsights/workspaces/contoso"
        );
        for (id, app) in [(GUID, false), (GUID, true), (resource.as_str(), false)] {
            for offer in offers(id, app, false).unwrap() {
                assert_eq!(
                    offer.route == Route::WorkspaceQueryApi,
                    offer.address.contains("/v1/workspaces/"),
                    "{}",
                    offer.address
                );
            }
        }
        assert_eq!(
            offers(GUID, false, false).unwrap()[0].route,
            Route::WorkspaceQueryApi
        );
    }

    #[test]
    fn a_hostile_id_makes_no_address() {
        for id in [
            "",
            "contoso",
            "..",
            "x@evil.example.com/",
            "/subscriptions/x",
            "/../..",
        ] {
            assert!(offers(id, false, false).is_err(), "{id}");
            assert!(offers(id, true, false).is_err(), "{id}");
        }
    }

    #[test]
    fn options_replace_only_their_own_lines() {
        let query = "// my note\n// sqlly timespan: P1D\n// sqlly endpoint: search\nT\n// sqlly timespan: P9D\n| count";
        let options = MonitorOptions {
            timespan: Some("PT4H".into()),
            search: false,
        };
        let changed = with_options(query, &options);
        assert_eq!(
            changed,
            "// sqlly timespan: PT4H\n// my note\nT\n// sqlly timespan: P9D\n| count"
        );
        assert_eq!(MonitorOptions::read(&changed).unwrap(), options);
        assert_eq!(with_options("\n\nT", &MonitorOptions::default()), "T");
    }

    #[test]
    fn missing_volume_is_not_zero() {
        let read = read_volume(&RawTable::from_text(
            &["TableName", "GB"],
            &[&["AppRequests", "1.5"], &["", "2"]],
        ));
        assert_eq!(read.len(), 1);
        assert_eq!(read[0].gb, Some(1.5));
        assert_eq!(read[0].billable_gb, None);
    }

    #[test]
    fn table_settings() {
        let read = read_table_settings(&serde_json::json!({"value": [
            {"name": "A", "properties": {"plan": "Basic", "retentionInDays": -1, "totalRetentionInDays": 90}},
            {"name": "B", "properties": {"plan": "Lake"}},
            {"name": "C"}
        ]}))
        .unwrap();
        assert!(read[0].plan.as_ref().unwrap().bills_queries());
        assert_eq!(read[0].retention_days, None);
        assert_eq!(read[0].total_retention_days, Some(90));
        assert_eq!(read[1].plan, Some(TablePlan::Other("Lake".into())));
        assert_eq!(read[2].plan, None);
        assert_eq!(read_table_settings(&serde_json::json!({"error": {}})), None);
    }
}
