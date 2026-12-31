//! The app commands an agent may run.
//!
//! Only commands that open a tool or arrange the workspace are listed. Left
//! out on purpose: anything that runs the user's SQL, commits or rolls back,
//! unlocks writes, edits or saves the user's text, exports connections or
//! credentials, or changes settings.

pub const APP_COMMANDS: &[(&str, &str)] = &[
    ("file.newQuery", "Open an empty query tab"),
    ("file.newNotebook", "Open a new notebook"),
    ("diagram.new", "Open an empty diagram"),
    ("diagram.library", "Open the saved diagrams"),
    ("graph.openStudio", "Open Graph Studio"),
    (
        "tools.relationshipGraph",
        "Show how the tables relate as a graph",
    ),
    ("tools.queryBuilder", "Open the visual query builder"),
    ("tools.activityMonitor", "Open the Activity Monitor"),
    ("tools.serverDashboard", "Open the server dashboard"),
    ("tools.connectionHealth", "Check the connection's health"),
    ("tools.schemaCompare", "Open schema compare"),
    ("tools.dataCompare", "Open data compare"),
    ("tools.schemaHistory", "Open schema history"),
    ("tools.queryStore", "Open Query Store"),
    ("tools.indexAnalyzer", "Open the index analyzer"),
    ("tools.diskUsage", "Show disk usage"),
    ("tools.objectBrowser", "Open the object browser"),
    ("tools.searchDatabaseValue", "Open search for a value"),
    ("tools.testDataGenerator", "Open the test data generator"),
    ("tools.securitySimulator", "Open the security simulator"),
    ("tools.sqlAgent", "Open SQL Server Agent jobs"),
    ("tools.extendedEvents", "Open Extended Events"),
    ("tools.fabricStudio", "Open Fabric Studio"),
    ("tools.reportServers", "Open Report Servers"),
    ("tools.modelExplorer", "Open the Model Explorer"),
    ("tools.sqlToKql", "Open the SQL to KQL translator"),
    ("kusto.extentXray", "Open Extent X-ray"),
    ("kusto.studio", "Open Kusto Studio"),
    (
        "kusto.connectionDetails",
        "Show which cluster and account the Kusto connection uses",
    ),
    ("tools.redisProfiler", "Open the Redis profiler"),
    (
        "tools.redisMemoryAnalyzer",
        "Open the Redis memory analyzer",
    ),
    ("tools.redisClusterTopology", "Show the Redis cluster"),
    (
        "tools.clickhouseHealthDoctor",
        "Open the ClickHouse Health Doctor",
    ),
    (
        "tools.clickhouseStorageStudio",
        "Open the ClickHouse Storage Studio",
    ),
    ("tools.savedCharts", "Open saved charts"),
    ("tools.chartDashboard", "Open the chart dashboard"),
    ("tools.resultSnapshots", "Open result snapshots"),
    ("query.history", "Show query history"),
    (
        "query.explainEstimated",
        "Show the estimated plan for the open tab",
    ),
    ("view.searchSchema", "Open schema search"),
    ("view.sqlLibrary", "Open the SQL library"),
    ("view.toggleSidebar", "Show or hide the sidebar"),
    ("view.toggleHistoryPanel", "Show or hide the history panel"),
    ("view.toggleResultsPane", "Show or hide the results"),
    (
        "view.toggleResultsMaximized",
        "Maximize or restore the results",
    ),
    ("view.detachResults", "Move the results to their own window"),
    ("view.reattachResults", "Bring the results back"),
    ("view.splitVertical", "Split the editor side by side"),
    ("view.splitHorizontal", "Split the editor top and bottom"),
    ("view.closeSplit", "Close the split"),
    ("schema.refresh", "Reload the schema"),
];

pub fn is_allowed(command: &str) -> bool {
    APP_COMMANDS.iter().any(|(id, _)| *id == command)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nothing_that_runs_sql_unlocks_or_exports_is_listed() {
        for id in [
            "query.execute",
            "query.executeNoRollback",
            "query.explainPlan",
            "transaction.commit",
            "safety.unlockWrites5m",
            "results.save_staged",
            "file.exportCredentials",
            "tools.preferences",
        ] {
            assert!(!is_allowed(id), "{id}");
        }
        for (id, _) in APP_COMMANDS {
            let risky = ["transaction.", "safety.", "file.export", "dbt.", "ai."];
            assert!(!risky.iter().any(|prefix| id.starts_with(prefix)), "{id}");
        }
    }
}
