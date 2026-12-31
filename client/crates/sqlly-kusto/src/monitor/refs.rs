//! Queries that read several workspaces, apps, resources or clusters.
//!
//! Identifiers have to be written out in the query (the service refuses a
//! variable there), so each one is checked and quoted here.

use sqlly_core::KustoEndpoint;
use sqlly_core::kusto_monitor::ArmScope;

use crate::text::{entity, string_literal};

/// Workspaces and apps one query may name.
/// learn.microsoft.com/azure/azure-monitor/logs/cross-workspace-query
pub const MAX_RESOURCES: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    Workspace,
    App,
    Resource,
}

impl RefKind {
    fn function(self) -> &'static str {
        match self {
            Self::Workspace => "workspace",
            Self::App => "app",
            Self::Resource => "resource",
        }
    }

    /// Names are refused although the service may take them: two workspaces
    /// can share one, and the query would then read the wrong one or fail.
    fn accepts(self, id: &str) -> bool {
        if id.starts_with('/') {
            return ArmScope::parse(id).is_ok_and(|scope| {
                let is = |wanted: &str| {
                    scope
                        .resource
                        .as_ref()
                        .is_some_and(|(kind, _)| kind.eq_ignore_ascii_case(wanted))
                };
                match self {
                    Self::Workspace => is("microsoft.operationalinsights/workspaces"),
                    Self::App => is("microsoft.insights/components"),
                    Self::Resource => true,
                }
            });
        }
        self != Self::Resource && id.len() == 36 && uuid::Uuid::parse_str(id).is_ok()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefError {
    NoResource,
    TooMany(usize),
    BadId(String),
    NoTable,
    BadCluster(String),
    NoDatabase,
}

/// `T` as it may stand after a dot.
fn table_name(table: &str) -> Result<String, RefError> {
    let table = table.trim();
    let mut chars = table.chars();
    let simple = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if table.is_empty() {
        Err(RefError::NoTable)
    } else if simple {
        Ok(table.to_string())
    } else {
        Ok(entity(table))
    }
}

/// The ids of a pasted list, one per line or separated by commas, without
/// repeats.
pub fn split_ids(text: &str) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    for id in text.split([',', '\n', '\r', ';']).map(str::trim) {
        if !id.is_empty() && !ids.iter().any(|known| known.eq_ignore_ascii_case(id)) {
            ids.push(id.to_string());
        }
    }
    ids
}

/// A query on `table` in every one of `ids`.
pub fn across(kind: RefKind, ids: &[String], table: &str) -> Result<String, RefError> {
    let table = table_name(table)?;
    if ids.is_empty() {
        return Err(RefError::NoResource);
    }
    if ids.len() > MAX_RESOURCES {
        return Err(RefError::TooMany(ids.len()));
    }
    if let Some(bad) = ids.iter().find(|id| !kind.accepts(id)) {
        return Err(RefError::BadId(bad.clone()));
    }
    let sources: Vec<String> = ids
        .iter()
        .map(|id| format!("{}({}).{table}", kind.function(), string_literal(id)))
        .collect();
    let body = "| where TimeGenerated > ago(1d)\n| take 100";
    Ok(match sources.as_slice() {
        [only] => format!("{only}\n{body}"),
        _ => format!("union\n    {}\n{body}", sources.join(",\n    ")),
    })
}

/// A query on an Azure Data Explorer table, from a workspace.
pub fn from_cluster(cluster: &str, database: &str, table: &str) -> Result<String, RefError> {
    let table = table_name(table)?;
    let endpoint = KustoEndpoint::parse(cluster.trim())
        .ok()
        .filter(|endpoint| !endpoint.local && endpoint.monitor.is_none())
        .ok_or_else(|| RefError::BadCluster(cluster.trim().to_string()))?;
    let database = Some(database.trim())
        .filter(|d| !d.is_empty())
        .map(str::to_string)
        .or(endpoint.database_from_path)
        .ok_or(RefError::NoDatabase)?;
    // The database is part of a path here: a slash would name another one.
    if database.contains(['/', '\\', '?', '#']) {
        return Err(RefError::NoDatabase);
    }
    Ok(format!(
        "adx({}).{table}\n| take 100",
        string_literal(&format!("{}/{database}", endpoint.base_url))
    ))
}

/// Adds Azure Resource Graph properties to log rows. `arg()` gives at most
/// its first 1,000 records, so the filter stands inside the parentheses.
pub fn with_resource_graph(table: &str) -> Result<String, RefError> {
    let table = table_name(table)?;
    Ok(format!(
        "{table}\n| where TimeGenerated > ago(1d)\n| join hint.remote=left (\n    arg(\"\").Resources\n    | where type =~ 'microsoft.compute/virtualmachines'\n    | project _ResourceId = tolower(id), location, tags\n) on _ResourceId\n| take 100"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GUID: &str = "11111111-2222-3333-4444-555555555555";

    fn guid(n: usize) -> String {
        format!("11111111-2222-3333-4444-{n:012}")
    }

    #[test]
    fn a_union_over_workspaces() {
        let one = across(RefKind::Workspace, &[GUID.into()], "Heartbeat").unwrap();
        assert!(one.starts_with(&format!("workspace('{GUID}').Heartbeat\n")));
        let two = across(RefKind::App, &[guid(1), guid(2)], "it's").unwrap();
        assert!(two.starts_with("union\n    app('"));
        assert!(two.contains(r").['it\'s'],"));
    }

    #[test]
    fn the_hundredth_resource_is_the_last() {
        let ids: Vec<String> = (0..101).map(guid).collect();
        assert!(across(RefKind::Workspace, &ids[..100], "T").is_ok());
        assert_eq!(
            across(RefKind::Workspace, &ids, "T"),
            Err(RefError::TooMany(101))
        );
        assert_eq!(
            across(RefKind::Workspace, &[], "T"),
            Err(RefError::NoResource)
        );
        assert_eq!(
            across(RefKind::Workspace, &ids[..1], " "),
            Err(RefError::NoTable)
        );
    }

    #[test]
    fn an_id_cannot_leave_its_quotes_or_name_another_kind() {
        let app = format!(
            "/subscriptions/{GUID}/resourceGroups/rg/providers/microsoft.insights/components/a"
        );
        assert!(across(RefKind::App, std::slice::from_ref(&app), "T").is_ok());
        assert!(across(RefKind::Resource, std::slice::from_ref(&app), "T").is_ok());
        assert!(across(RefKind::Workspace, &[app], "T").is_err());
        for bad in ["contoso", "x').T | union workspace('y", ""] {
            assert_eq!(
                across(RefKind::Workspace, &[bad.to_string()], "T"),
                Err(RefError::BadId(bad.into()))
            );
        }
        assert!(across(RefKind::Resource, &[GUID.into()], "T").is_err());
    }

    #[test]
    fn a_cluster_reference_needs_a_real_cluster() {
        let query = from_cluster("https://help.kusto.windows.net/Samples", "", "T").unwrap();
        assert!(query.starts_with("adx('https://help.kusto.windows.net/Samples').T"));
        for bad in [
            "https://help.kusto.windows.net.evil.example",
            "https://ade.loganalytics.io/subscriptions/x",
            "",
        ] {
            assert!(
                matches!(from_cluster(bad, "db", "T"), Err(RefError::BadCluster(_))),
                "{bad}"
            );
        }
        let bare = "https://help.kusto.windows.net";
        assert_eq!(from_cluster(bare, "", "T"), Err(RefError::NoDatabase));
        assert_eq!(from_cluster(bare, "a/b", "T"), Err(RefError::NoDatabase));
    }

    #[test]
    fn pasted_lists() {
        assert_eq!(split_ids("a, b\r\nA\n\n;c"), ["a", "b", "c"]);
    }
}
