//! Checks a Fabric SQL connection for row filters, masks and OneLake roles
//! after a run on it, for the chip above the results. A few small catalog
//! reads per connection, kept for a while, never repeated for each run.

use std::collections::HashMap;
use std::sync::Arc;

use chrono::{DateTime, Duration, Utc};
use gpui::{Context, Entity, WeakEntity};
use sqlly_core::{CellValue, ConnectionProfile, DatabaseType};
use sqlly_fabric::governance::RowSet;
use sqlly_fabric::governance::restrictions::{RestrictionReport, SqlProbe};

use super::AppView;
use crate::results::{RestrictionSource, ResultsView};

/// How long an answer stands before the connection is asked again.
const KEEP_MINUTES: i64 = 15;
const PROBE_ROWS: usize = 501;

enum Held {
    /// Being read; these views get the answer.
    Reading(Vec<WeakEntity<ResultsView>>),
    Known(Arc<RestrictionReport>, DateTime<Utc>),
}

#[derive(Default)]
pub(super) struct RestrictionChecks {
    held: HashMap<RestrictionSource, Held>,
}

/// The key of a Fabric SQL connection; `None` for every other connection.
fn fabric_key(profile: &ConnectionProfile) -> Option<RestrictionSource> {
    if !matches!(
        profile.database_type,
        DatabaseType::AzureSqlDatabase | DatabaseType::SqlServer
    ) {
        return None;
    }
    let server = profile.server.trim().to_lowercase();
    let server = server.strip_prefix("tcp:").unwrap_or(&server);
    let host = server.split(',').next().unwrap_or(server).trim();
    sqlly_fabric::endpoint::is_trusted_sql_host(host).then(|| {
        (
            profile.id.0,
            host.to_string(),
            profile
                .database
                .as_deref()
                .unwrap_or_default()
                .trim()
                .to_lowercase(),
        )
    })
}

/// The first result set as text, as the readers in `sqlly_fabric` take it.
pub(crate) fn row_set(set: crate::tool_dialog::ToolQuerySet) -> RowSet {
    RowSet {
        columns: set.columns.into_iter().map(|c| c.name).collect(),
        rows: set
            .rows
            .into_iter()
            .map(|row| {
                row.into_iter()
                    .map(|cell| match cell {
                        CellValue::Null | CellValue::Bytes(_) => None,
                        CellValue::Bool(b) => Some(if b { "1" } else { "0" }.to_string()),
                        CellValue::I64(n) => Some(n.to_string()),
                        CellValue::F64(n) => Some(n.to_string()),
                        CellValue::String(s) => Some(s),
                    })
                    .collect()
            })
            .collect(),
    }
}

impl AppView {
    /// Shows on `results` what is known to restrict data on `profile`,
    /// asking the connection when it has not been asked lately. Clears the
    /// chip for a connection that is not a Fabric SQL endpoint, or when the
    /// user turned the check off.
    pub(super) fn show_restrictions(
        &mut self,
        profile: &ConnectionProfile,
        results: &Entity<ResultsView>,
        cx: &mut Context<Self>,
    ) {
        let key = fabric_key(profile).filter(|_| {
            crate::preferences::ResultFormattingPreferences::load().check_fabric_restrictions
        });
        let held = key
            .as_ref()
            .and_then(|key| self.restriction_checks.held.get_mut(key));
        let known = match held {
            Some(Held::Known(report, at)) if Utc::now() - *at < Duration::minutes(KEEP_MINUTES) => {
                Some(report.clone())
            }
            _ => None,
        };
        let done = known.is_some();
        results.update(cx, |view, cx| {
            view.set_restriction_source(key.clone());
            view.set_restrictions(known);
            cx.notify();
        });
        let Some(key) = key.filter(|_| !done) else {
            return;
        };
        if let Some(Held::Reading(waiting)) = self.restriction_checks.held.get_mut(&key) {
            waiting.push(results.downgrade());
            return;
        }
        self.restriction_checks
            .held
            .insert(key.clone(), Held::Reading(vec![results.downgrade()]));
        let services = self.services_for_profile(profile);
        let profile = profile.clone();
        let read = async move {
            let mut report = RestrictionReport::default();
            for probe in SqlProbe::ALL {
                let outcome = crate::tool_dialog::execute_collect_with_cap(
                    &services,
                    &profile,
                    probe.sql(),
                    PROBE_ROWS,
                )
                .await;
                report.add_sql(
                    probe,
                    match outcome.error {
                        Some(error) => Err(error),
                        None => Ok(row_set(outcome.sets.into_iter().next().unwrap_or_default())),
                    },
                );
            }
            report
        };
        let task = crate::tokio_handle().spawn(read);
        cx.spawn(async move |this, cx| {
            let report = task.await.ok().map(Arc::new);
            let _ = this.update(cx, |app, cx| {
                let checks = &mut app.restriction_checks.held;
                let waiting = match checks.remove(&key) {
                    Some(Held::Reading(waiting)) => waiting,
                    _ => Vec::new(),
                };
                // Reading failed outright: the next run asks again.
                let Some(report) = report else {
                    return;
                };
                checks.insert(key.clone(), Held::Known(report.clone(), Utc::now()));
                for view in waiting {
                    let _ = view.update(cx, |view, cx| {
                        // The view may have run on another connection since.
                        if view.restriction_source() == Some(&key) {
                            view.set_restrictions(Some(report.clone()));
                            cx.notify();
                        }
                    });
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(server: &str) -> ConnectionProfile {
        ConnectionProfile::azure_sql_entra_browser("n", server, "Sales")
    }

    #[test]
    fn only_fabric_sql_connections_are_checked() {
        let key = fabric_key(&profile("tcp:abc.datawarehouse.fabric.microsoft.com,1433")).unwrap();
        assert_eq!(key.1, "abc.datawarehouse.fabric.microsoft.com");
        assert_eq!(key.2, "sales");
        assert!(fabric_key(&profile("x.database.windows.net")).is_none());
        assert!(fabric_key(&profile("fabric.microsoft.com.evil.example")).is_none());
        let mut kusto = profile("a.z0.kusto.fabric.microsoft.com");
        kusto.database_type = DatabaseType::Kusto;
        assert!(fabric_key(&kusto).is_none());
    }
}
