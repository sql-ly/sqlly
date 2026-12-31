//! Cluster health from `.show diagnostics`, plus the findings the other
//! health reads add. A value the cluster did not report is never read as
//! good news: [`Verdict::Healthy`] needs both flags, stated.

use chrono::{DateTime, Utc};

use crate::RawTable;
use crate::capacity::{CapacityRow, Headroom};

pub const SHOW_DIAGNOSTICS: &str = ".show diagnostics";
pub const SHOW_NODES: &str = ".show cluster";
pub const SHOW_VERSION: &str = ".show version";
pub const SHOW_VIEWS: &str = ".show materialized-views";

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diagnostics {
    pub is_healthy: Option<bool>,
    pub not_healthy_reason: Option<String>,
    pub is_attention_required: Option<bool>,
    pub attention_required_reason: Option<String>,
    pub is_scale_out_required: Option<bool>,
    pub machines_total: Option<i64>,
    pub machines_offline: Option<i64>,
    pub machines_suspended: Option<i64>,
    pub node_last_restarted: Option<DateTime<Utc>>,
    pub is_row_store_unhealthy: Option<bool>,
    pub is_data_warming_required: Option<bool>,
    pub failed_ingest_operations: Option<i64>,
    pub failed_merge_operations: Option<i64>,
    pub export_lateness_minutes: Option<i64>,
    pub product_version: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    Unhealthy,
    AttentionRequired,
    Healthy,
    /// Healthy by its own flag, but whether it needs attention was not said.
    AttentionUnknown,
    /// The cluster did not say whether it is healthy.
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Critical,
    Warning,
    Info,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Finding {
    NotHealthy {
        reason: Option<String>,
    },
    MachinesOffline {
        offline: i64,
        total: Option<i64>,
    },
    RowStoreUnhealthy,
    CapacityFull {
        resource: String,
        total: Option<i64>,
    },
    ViewUnhealthy {
        name: String,
    },
    AttentionRequired {
        reason: Option<String>,
    },
    ScaleOutRequired,
    MachinesSuspended {
        count: i64,
    },
    ViewDisabled {
        name: String,
    },
    IngestionFailures {
        count: i64,
    },
    MergeFailures {
        count: i64,
    },
    ExportsLate {
        minutes: i64,
    },
    DataWarming,
}

impl Finding {
    pub fn severity(&self) -> Severity {
        match self {
            Self::NotHealthy { .. } | Self::MachinesOffline { .. } | Self::RowStoreUnhealthy => {
                Severity::Critical
            }
            Self::CapacityFull { .. }
            | Self::ViewUnhealthy { .. }
            | Self::AttentionRequired { .. }
            | Self::ScaleOutRequired
            | Self::MachinesSuspended { .. }
            | Self::ViewDisabled { .. }
            | Self::IngestionFailures { .. }
            | Self::MergeFailures { .. } => Severity::Warning,
            Self::ExportsLate { .. } | Self::DataWarming => Severity::Info,
        }
    }
}

/// `None` when the command returned no row, which says nothing about health.
pub fn parse_diagnostics(table: &RawTable) -> Option<Diagnostics> {
    if table.rows.is_empty() {
        return None;
    }
    let flag = |name: &str| table.boolean(0, &[name]);
    let count = |name: &str| table.integer(0, &[name]);
    let text = |name: &str| table.text(0, &[name]);
    Some(Diagnostics {
        is_healthy: flag("IsHealthy"),
        not_healthy_reason: text("NotHealthyReason"),
        is_attention_required: flag("IsAttentionRequired"),
        attention_required_reason: text("AttentionRequiredReason"),
        is_scale_out_required: flag("IsScaleOutRequired"),
        machines_total: count("MachinesTotal"),
        machines_offline: count("MachinesOffline"),
        machines_suspended: count("MachinesSuspended"),
        node_last_restarted: table.time(0, &["NodeLastRestartedOn"]),
        is_row_store_unhealthy: flag("IsRowStoreUnhealthy"),
        is_data_warming_required: flag("IsDataWarmingRequired"),
        failed_ingest_operations: count("FailedIngestOperations"),
        failed_merge_operations: count("FailedMergeOperations"),
        export_lateness_minutes: count("MaxContinuousExportLatenessMinutes"),
        product_version: table
            .text(0, &["ProductVersion"])
            .or_else(|| table.text(0, &["BuildVersion"])),
    })
}

impl Diagnostics {
    pub fn verdict(&self) -> Verdict {
        match (self.is_healthy, self.is_attention_required) {
            (Some(false), _) => Verdict::Unhealthy,
            (_, Some(true)) => Verdict::AttentionRequired,
            (Some(true), Some(false)) => Verdict::Healthy,
            (Some(true), None) => Verdict::AttentionUnknown,
            (None, _) => Verdict::Unknown,
        }
    }

    pub fn findings(&self) -> Vec<Finding> {
        let above_zero = |value: Option<i64>| value.filter(|n| *n > 0);
        let mut out = Vec::new();
        if self.is_healthy == Some(false) {
            out.push(Finding::NotHealthy {
                reason: self.not_healthy_reason.clone(),
            });
        }
        if self.is_attention_required == Some(true) {
            out.push(Finding::AttentionRequired {
                reason: self.attention_required_reason.clone(),
            });
        }
        if let Some(offline) = above_zero(self.machines_offline) {
            out.push(Finding::MachinesOffline {
                offline,
                total: self.machines_total,
            });
        }
        if self.is_row_store_unhealthy == Some(true) {
            out.push(Finding::RowStoreUnhealthy);
        }
        if self.is_scale_out_required == Some(true) {
            out.push(Finding::ScaleOutRequired);
        }
        if let Some(count) = above_zero(self.machines_suspended) {
            out.push(Finding::MachinesSuspended { count });
        }
        if let Some(count) = above_zero(self.failed_ingest_operations) {
            out.push(Finding::IngestionFailures { count });
        }
        if let Some(count) = above_zero(self.failed_merge_operations) {
            out.push(Finding::MergeFailures { count });
        }
        if let Some(minutes) = above_zero(self.export_lateness_minutes) {
            out.push(Finding::ExportsLate { minutes });
        }
        if self.is_data_warming_required == Some(true) {
            out.push(Finding::DataWarming);
        }
        out
    }
}

pub fn capacity_findings(rows: &[CapacityRow]) -> Vec<Finding> {
    rows.iter()
        .filter(|row| row.headroom() == Headroom::Full)
        .map(|row| Finding::CapacityFull {
            resource: row.resource.clone(),
            total: row.total,
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub struct ViewHealth {
    pub name: String,
    pub is_healthy: Option<bool>,
    pub is_enabled: Option<bool>,
}

/// Views with trouble first, then by name.
pub fn parse_views(table: &RawTable) -> Vec<ViewHealth> {
    let mut views: Vec<ViewHealth> = (0..table.rows.len())
        .filter_map(|row| {
            Some(ViewHealth {
                name: table.text(row, &["Name"])?,
                is_healthy: table.boolean(row, &["IsHealthy"]),
                is_enabled: table.boolean(row, &["IsEnabled"]),
            })
        })
        .collect();
    views.sort_by(|a, b| {
        let fine = |v: &ViewHealth| v.is_healthy == Some(true) && v.is_enabled == Some(true);
        fine(a).cmp(&fine(b)).then_with(|| a.name.cmp(&b.name))
    });
    views
}

pub fn view_findings(views: &[ViewHealth]) -> Vec<Finding> {
    views
        .iter()
        .filter_map(|view| {
            let name = view.name.clone();
            if view.is_healthy == Some(false) {
                Some(Finding::ViewUnhealthy { name })
            } else if view.is_enabled == Some(false) {
                Some(Finding::ViewDisabled { name })
            } else {
                None
            }
        })
        .collect()
}

/// The one row of a wide result as a property and value list.
pub fn properties(table: &RawTable, property: &str, value: &str) -> RawTable {
    let rows: Vec<Vec<String>> = table
        .columns
        .iter()
        .map(|c| {
            let text = table.text(0, &[c.name.as_str()]).unwrap_or_default();
            vec![c.name.clone(), text]
        })
        .collect();
    let rows: Vec<Vec<&str>> = rows
        .iter()
        .map(|row| row.iter().map(String::as_str).collect())
        .collect();
    let rows: Vec<&[&str]> = rows.iter().map(Vec::as_slice).collect();
    RawTable::from_text(&[property, value], &rows)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(columns: &[&str], row: &[&str]) -> Diagnostics {
        parse_diagnostics(&RawTable::from_text(columns, &[row])).expect("one row")
    }

    #[test]
    fn healthy_needs_both_flags_stated() {
        let both = ["IsHealthy", "IsAttentionRequired"];
        assert_eq!(read(&both, &["1", "0"]).verdict(), Verdict::Healthy);
        assert_eq!(read(&both, &["0", "0"]).verdict(), Verdict::Unhealthy);
        assert_eq!(
            read(&both, &["1", "1"]).verdict(),
            Verdict::AttentionRequired
        );
        // Missing, blank or unreadable is never healthy.
        assert_eq!(
            read(&["IsHealthy"], &["1"]).verdict(),
            Verdict::AttentionUnknown
        );
        assert_eq!(read(&both, &["", "0"]).verdict(), Verdict::Unknown);
        assert_eq!(read(&both, &["maybe", "0"]).verdict(), Verdict::Unknown);
        assert_eq!(read(&["MachinesTotal"], &["2"]).verdict(), Verdict::Unknown);
        assert_eq!(
            parse_diagnostics(&RawTable::from_text(&["IsHealthy"], &[])),
            None
        );
    }

    #[test]
    fn findings_carry_the_clusters_own_reason() {
        let d = read(
            &[
                "NotHealthyReason",
                "IsHealthy",
                "MachinesOffline",
                "MachinesTotal",
                "IsScaleOutRequired",
                "FailedIngestOperations",
            ],
            &["[Not healthy due to: disk]", "false", "1", "4", "1", "0"],
        );
        assert_eq!(
            d.findings(),
            [
                Finding::NotHealthy {
                    reason: Some("[Not healthy due to: disk]".into())
                },
                Finding::MachinesOffline {
                    offline: 1,
                    total: Some(4)
                },
                Finding::ScaleOutRequired,
            ]
        );
    }

    #[test]
    fn views_in_trouble_come_first_and_missing_flags_are_not_findings() {
        let views = parse_views(&RawTable::from_text(
            &["Name", "IsHealthy", "IsEnabled"],
            &[
                &["a", "1", "1"],
                &["b", "1", "0"],
                &["c", "0", "1"],
                &["d", "", ""],
            ],
        ));
        assert_eq!(views.last().map(|v| v.name.as_str()), Some("a"));
        assert_eq!(
            view_findings(&views),
            [
                Finding::ViewDisabled { name: "b".into() },
                Finding::ViewUnhealthy { name: "c".into() },
            ]
        );
    }

    #[test]
    fn full_capacity_is_a_finding() {
        let rows = crate::capacity::parse(&RawTable::from_text(
            &["Resource", "Total", "Consumed", "Remaining"],
            &[
                &["ingestions", "4", "4", "0"],
                &["data-export", "4", "0", "4"],
            ],
        ));
        assert_eq!(
            capacity_findings(&rows),
            [Finding::CapacityFull {
                resource: "ingestions".into(),
                total: Some(4)
            }]
        );
    }

    #[test]
    fn properties_turn_the_row_on_its_side() {
        let table = RawTable::from_text(&["IsHealthy", "Reason"], &[&["1", ""]]);
        let flat = properties(&table, "P", "V");
        assert_eq!(flat.text(0, &["P"]).as_deref(), Some("IsHealthy"));
        assert_eq!(flat.text(0, &["V"]).as_deref(), Some("1"));
        assert_eq!(flat.text(1, &["V"]), None);
    }
}
