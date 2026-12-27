//! Who runs which report, from the execution log in the report server's
//! database. Neither web API has it, so it is read over a normal SQL Server
//! connection with a query this module supplies.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::{ItemKind, path_key};
use crate::report::Inventory;
use crate::say;
use crate::text::Text;

/// Where most installations keep it.
pub const DEFAULT_DATABASE: &str = "ReportServer";

/// Totals per report. `ExecutionLogStorage` and `Catalog` rather than the
/// `ExecutionLog3` view, whose text columns make grouping slow. Data
/// refreshes and other non-report events have `RequestType` 2 and up.
pub fn usage_query(database: &str) -> String {
    let db = quote_name(database);
    format!(
        "SELECT c.[Path] AS report_path, \
COUNT_BIG(*) AS runs, \
SUM(CASE WHEN e.RequestType = 1 THEN 1 ELSE 0 END) AS subscription_runs, \
SUM(CASE WHEN e.[Status] <> N'rsSuccess' THEN 1 ELSE 0 END) AS failures, \
COUNT(DISTINCT e.UserName) AS users, \
CONVERT(varchar(33), MAX(e.TimeStart), 126) AS last_run, \
CONVERT(varchar(33), MAX(CASE WHEN e.[Status] <> N'rsSuccess' THEN e.TimeStart END), 126) AS last_failure, \
MAX(CASE WHEN e.[Status] <> N'rsSuccess' THEN CONVERT(nvarchar(64), e.[Status]) END) AS failure_status, \
AVG(CONVERT(bigint, e.TimeDataRetrieval) + e.TimeProcessing + e.TimeRendering) AS average_ms \
FROM {db}.dbo.ExecutionLogStorage AS e WITH (NOLOCK) \
JOIN {db}.dbo.[Catalog] AS c WITH (NOLOCK) ON c.ItemID = e.ReportID \
WHERE e.RequestType IN (0, 1) \
GROUP BY c.[Path] ORDER BY c.[Path];"
    )
}

/// How far back the log goes, how long the server keeps it and whether it
/// writes one at all.
pub fn retention_query(database: &str) -> String {
    let db = quote_name(database);
    format!(
        "SELECT (SELECT CONVERT(varchar(33), MIN(TimeStart), 126) FROM {db}.dbo.ExecutionLogStorage WITH (NOLOCK)) AS first_run, \
(SELECT TOP (1) CONVERT(nvarchar(20), [Value]) FROM {db}.dbo.ConfigurationInfo WITH (NOLOCK) WHERE [Name] = N'ExecutionLogDaysKept') AS days_kept, \
(SELECT TOP (1) CONVERT(nvarchar(20), [Value]) FROM {db}.dbo.ConfigurationInfo WITH (NOLOCK) WHERE [Name] = N'EnableExecutionLogging') AS logging;"
    )
}

fn quote_name(name: &str) -> String {
    format!("[{}]", name.replace(']', "]]"))
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportUsage {
    pub path: String,
    pub runs: u64,
    pub subscription_runs: u64,
    pub failures: u64,
    pub users: u64,
    pub last_run: Option<DateTime<Utc>>,
    pub last_failure: Option<DateTime<Utc>>,
    pub failure_status: Option<String>,
    pub average_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageLog {
    pub reports: Vec<ReportUsage>,
    pub first_run: Option<DateTime<Utc>>,
    /// `None` when unlimited or not known.
    pub days_kept: Option<u32>,
    /// The server was told not to write the log.
    #[serde(default)]
    pub turned_off: bool,
}

impl UsageLog {
    /// Rows as text, in the order of the queries' columns.
    pub fn from_rows(rows: &[Vec<Option<String>>], retention: &[Vec<Option<String>>]) -> Self {
        let cell = |row: &[Option<String>], i: usize| row.get(i).cloned().flatten();
        let number = |row: &[Option<String>], i: usize| {
            cell(row, i).and_then(|v| v.trim().parse::<u64>().ok())
        };
        let date = |row: &[Option<String>], i: usize| {
            cell(row, i).and_then(|v| crate::soap::read_date(&v))
        };
        let reports = rows
            .iter()
            .filter_map(|row| {
                Some(ReportUsage {
                    path: cell(row, 0).filter(|p| !p.is_empty())?,
                    runs: number(row, 1).unwrap_or(0),
                    subscription_runs: number(row, 2).unwrap_or(0),
                    failures: number(row, 3).unwrap_or(0),
                    users: number(row, 4).unwrap_or(0),
                    last_run: date(row, 5),
                    last_failure: date(row, 6),
                    failure_status: cell(row, 7),
                    average_ms: number(row, 8),
                })
            })
            .collect();
        let head = retention.first().map(Vec::as_slice).unwrap_or(&[]);
        Self {
            reports,
            first_run: date(head, 0),
            days_kept: cell(head, 1).and_then(|v| v.trim().parse().ok()),
            turned_off: cell(head, 2).is_some_and(|v| v.trim().eq_ignore_ascii_case("false")),
        }
    }

    /// Why a report without a run in this log may well be in use.
    pub fn doubt(&self, inventory: &Inventory) -> Option<Text> {
        let known: BTreeSet<String> = inventory.items.iter().map(|i| path_key(&i.path)).collect();
        if self.turned_off {
            Some(say!(
                "usage.turned_off",
                "This server does not write its execution log, so newer runs are missing and nothing can be called unused"
            ))
        } else if self.reports.is_empty() {
            Some(say!(
                "usage.empty",
                "The execution log has no runs at all, so nothing can be called unused"
            ))
        } else if !self
            .reports
            .iter()
            .any(|r| known.contains(&path_key(&r.path)))
        {
            Some(say!(
                "usage.other_server",
                "None of the reports in this log are on this server. Check that it is the right report server database"
            ))
        } else {
            None
        }
    }

    pub fn by_path(&self) -> BTreeMap<String, &ReportUsage> {
        self.reports
            .iter()
            .map(|r| (path_key(&r.path), r))
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UnusedReport {
    pub path: String,
    /// Reports the log says nothing about when their parent runs.
    pub used_by: Vec<String>,
    pub subscriptions: usize,
}

/// Reports with no run in the log. Reports others show are listed with those,
/// because the log does not record a subreport or a linked report's original.
/// Empty when [`UsageLog::doubt`] has a reason not to call anything unused.
pub fn unused(inventory: &Inventory, log: &UsageLog) -> Vec<UnusedReport> {
    if log.doubt(inventory).is_some() {
        return Vec::new();
    }
    let ran: BTreeSet<String> = log.reports.iter().map(|r| path_key(&r.path)).collect();
    let names = crate::report::NameIndex::new(&inventory.items);
    let mut parents: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for entry in &inventory.entries {
        let mut add = |target: Option<String>| {
            if let Some(target) = target {
                parents
                    .entry(path_key(&target))
                    .or_default()
                    .insert(entry.path.clone());
            }
        };
        add(entry.link.clone());
        if entry.kind == ItemKind::Report {
            for subreport in &entry.definition.subreports {
                add(names.find(subreport, &entry.path, ItemKind::Report));
            }
        }
    }
    inventory
        .entries
        .iter()
        .filter(|e| e.kind.is_paginated() && !ran.contains(&path_key(&e.path)))
        .map(|e| UnusedReport {
            path: e.path.clone(),
            used_by: parents
                .get(&path_key(&e.path))
                .into_iter()
                .flatten()
                .cloned()
                .collect(),
            subscriptions: e.subscriptions.len(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::CatalogItem;
    use crate::report::ReportEntry;

    #[test]
    fn names_are_quoted() {
        let sql = usage_query("Report]Server; DROP");
        assert!(sql.contains("[Report]]Server; DROP].dbo.ExecutionLogStorage"));
    }

    #[test]
    fn rows_become_a_log() {
        let s = |v: &str| Some(v.to_owned());
        let log = UsageLog::from_rows(
            &[vec![
                s("/A"),
                s("5"),
                s("1"),
                s("2"),
                s("3"),
                s("2026-01-02T03:04:05.123"),
                None,
                None,
                s("40"),
            ]],
            &[vec![s("2025-12-01T00:00:00"), s("60"), s("True")]],
        );
        assert!(!log.turned_off);
        assert_eq!(log.reports[0].runs, 5);
        assert!(log.reports[0].last_run.is_some());
        assert_eq!(log.days_kept, Some(60));
        assert_eq!(UsageLog::from_rows(&[], &[]).days_kept, None);
    }

    #[test]
    fn unused_reports_name_the_reports_that_show_them() {
        let entry = |path: &str, link: Option<&str>| ReportEntry {
            path: path.into(),
            kind: if link.is_some() {
                ItemKind::LinkedReport
            } else {
                ItemKind::Report
            },
            link: link.map(str::to_owned),
            ..ReportEntry::default()
        };
        let mut parent = entry("/S/Parent", None);
        parent.definition.subreports = vec!["Child".into()];
        let inventory = Inventory {
            items: ["/S/Parent", "/S/Child", "/S/Alone"]
                .map(|p| CatalogItem::new(p, ItemKind::Report))
                .to_vec(),
            entries: vec![parent, entry("/S/Child", None), entry("/S/Alone", None)],
            ..Inventory::default()
        };
        let log = UsageLog {
            reports: vec![ReportUsage {
                path: "/s/parent".into(),
                runs: 1,
                ..ReportUsage::default()
            }],
            ..UsageLog::default()
        };
        for useless in [
            UsageLog::default(),
            UsageLog {
                turned_off: true,
                ..log.clone()
            },
            UsageLog {
                reports: vec![ReportUsage {
                    path: "/Elsewhere".into(),
                    ..ReportUsage::default()
                }],
                ..UsageLog::default()
            },
        ] {
            assert!(useless.doubt(&inventory).is_some());
            assert!(unused(&inventory, &useless).is_empty());
        }
        let found = unused(&inventory, &log);
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].used_by, ["/S/Parent"]);
        assert!(found[1].used_by.is_empty());
    }
}
