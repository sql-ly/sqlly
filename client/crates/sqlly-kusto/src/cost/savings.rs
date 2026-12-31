//! What stopping, scaling and resizing would save, and the text that applies
//! each. The scripts run in the user's own shell, signed in as they are;
//! SQLLY never sends them.
//!
//! Commands: learn.microsoft.com/cli/azure/kusto/cluster. Properties:
//! learn.microsoft.com/azure/templates/microsoft.kusto/clusters.

use sqlly_core::KustoEndpoint;

use super::{Decimal, Sku};
use crate::metrics::Home;

const HOURS_PER_WEEK: u64 = 168;

/// The part of a month's compute that `hours_per_day` on `days_per_week`
/// leaves unused. Only for pay as you go: a reservation is paid regardless.
pub fn stopped_saving(
    full_month_compute: Decimal,
    hours_per_day: Decimal,
    days_per_week: Decimal,
) -> Option<Decimal> {
    if hours_per_day > Decimal::whole(24) || days_per_week > Decimal::whole(7) {
        return None;
    }
    let week = Decimal::whole(HOURS_PER_WEEK);
    let idle = week.less(hours_per_day.times(days_per_week)?);
    full_month_compute.times(idle)?.over(week)
}

/// A month at `average` nodes against `nodes` all month. `None` when the
/// average is higher, which would cost more, not save.
pub fn autoscale_saving(node_month: Decimal, nodes: u64, average: Decimal) -> Option<Decimal> {
    let nodes = Decimal::whole(nodes);
    if average > nodes {
        return None;
    }
    nodes.less(average).times(node_month)
}

/// The cluster a script names. Holds only names that need no escaping in any
/// shell once they are in double quotes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AzTarget {
    cluster: String,
    resource_group: String,
}

impl AzTarget {
    /// A blank resource group becomes a placeholder to fill in. `None` for a
    /// name Azure would not accept.
    pub fn new(cluster: &str, resource_group: &str) -> Option<Self> {
        let cluster = cluster.trim().to_ascii_lowercase();
        let group = resource_group.trim();
        let cluster_ok =
            (4..=22).contains(&cluster.len()) && cluster.bytes().all(|b| b.is_ascii_alphanumeric());
        let group_ok = group.chars().count() <= 90
            && !group.ends_with('.')
            && group
                .chars()
                .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.' | '(' | ')'));
        (cluster_ok && group_ok).then(|| Self {
            cluster,
            resource_group: if group.is_empty() {
                "YOUR-RESOURCE-GROUP".to_string()
            } else {
                group.to_string()
            },
        })
    }

    /// The cluster behind a connection's address. `None` for an address that
    /// is no `Microsoft.Kusto/clusters` resource of a cloud the Azure CLI
    /// knows, such as a Synapse pool, Fabric or Azure Monitor.
    pub fn of_server(server: &str, resource_group: &str) -> Option<Self> {
        if !matches!(Home::of(server), Home::Azure(_)) {
            return None;
        }
        let host = KustoEndpoint::parse(server).ok()?.host;
        let host = host.strip_prefix("ingest-").unwrap_or(&host);
        Self::new(host.split_once('.')?.0, resource_group)
    }

    fn command(&self, verb: &str, options: &str) -> String {
        format!(
            "az kusto cluster {verb} --name \"{}\" --resource-group \"{}\"{options}\n",
            self.cluster, self.resource_group
        )
    }
}

pub fn start_stop_script(target: &AzTarget) -> String {
    format!(
        "# Needs the Azure CLI's kusto extension: az extension add --name kusto\n# While stopped, nothing can be queried or ingested.\n{}\n# Start it again:\n{}",
        target.command("stop", ""),
        target.command("start", "")
    )
}

pub fn autostop_script(target: &AzTarget, on: bool) -> String {
    target.command("update", &format!(" --enable-auto-stop {on}"))
}

/// `None` unless `2 <= min <= max`.
pub fn autoscale_script(target: &AzTarget, min: u64, max: u64) -> Option<String> {
    (min >= 2 && min <= max).then(|| {
        target.command(
            "update",
            &format!(
                " --optimized-autoscale version=1 is-enabled=true minimum={min} maximum={max}"
            ),
        )
    })
}

pub fn resize_script(target: &AzTarget, sku: &Sku, nodes: u64) -> String {
    format!(
        "# Changing the size can interrupt the cluster for one to three minutes.\n{}",
        target.command(
            "update",
            &format!(
                " --sku name=\"{}\" capacity={nodes} tier=\"Standard\"",
                sku.name
            )
        )
    )
}

/// The auto-stop and autoscale part of the cluster's ARM template, to merge
/// into the exported one. Deployed on its own it would reset what it omits.
pub fn arm_fragment(target: &AzTarget, autostop: bool, autoscale: Option<(u64, u64)>) -> String {
    let mut properties = serde_json::json!({ "enableAutoStop": autostop });
    if let Some((minimum, maximum)) = autoscale {
        properties["optimizedAutoscale"] = serde_json::json!({
            "version": 1,
            "isEnabled": true,
            "minimum": minimum,
            "maximum": maximum,
        });
    }
    let resource = serde_json::json!({
        "type": "Microsoft.Kusto/clusters",
        "apiVersion": "2025-02-14",
        "name": target.cluster,
        "properties": properties,
    });
    serde_json::to_string_pretty(&resource).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::super::prices::tests::d;
    use super::super::sku;
    use super::*;

    #[test]
    fn office_hours_save_the_other_hours() {
        // 50 of 168 hours run, so 118/168 of 1,680 is saved.
        assert_eq!(stopped_saving(d("1680"), d("10"), d("5")), Some(d("1180")));
        assert_eq!(
            stopped_saving(d("1680"), d("24"), d("7")),
            Some(Decimal::ZERO)
        );
        assert_eq!(stopped_saving(d("1680"), d("25"), d("5")), None);
    }

    #[test]
    fn autoscale_never_reports_an_increase_as_a_saving() {
        assert_eq!(autoscale_saving(d("500"), 6, d("3.5")), Some(d("1250")));
        assert_eq!(autoscale_saving(d("500"), 2, d("3")), None);
    }

    #[test]
    fn a_name_that_could_run_something_is_refused() {
        for bad in [
            "a",
            "my cluster",
            "x\"; rm -rf",
            "$(whoami)",
            "clusters`id`",
        ] {
            assert_eq!(AzTarget::new(bad, "rg"), None, "{bad}");
        }
        for bad in ["rg\" --yes", "rg$(id)", "rg;ls", "rg.", "a b", "a\nb"] {
            assert_eq!(AzTarget::new("mycluster", bad), None, "{bad}");
        }
        assert!(AzTarget::new("mycluster", "rg-1_(x).y").is_some());
        let blank = AzTarget::new("MyCluster", " ").unwrap();
        assert!(autostop_script(&blank, true).contains(
            "--name \"mycluster\" --resource-group \"YOUR-RESOURCE-GROUP\" --enable-auto-stop true"
        ));
    }

    #[test]
    fn only_an_azure_data_explorer_cluster_gets_scripts() {
        for server in [
            "https://mycluster.westeurope.kusto.windows.net/Samples",
            "https://ingest-mycluster.westeurope.kusto.windows.net",
            "https://mycluster.chinaeast2.kusto.chinacloudapi.cn",
            "https://mycluster.usgovvirginia.kusto.usgovcloudapi.net",
        ] {
            assert_eq!(
                AzTarget::of_server(server, "rg"),
                AzTarget::new("mycluster", "rg"),
                "{server}"
            );
        }
        for server in [
            "https://mypool.myworkspace.kusto.azuresynapse.net",
            "https://trdabc.z1.kusto.fabric.microsoft.com",
            "https://adesomething.kusto.data.microsoft.com",
            "https://management.azure.com",
            "https://api.loganalytics.azure.com/v1/workspaces/11111111-2222-3333-4444-555555555555",
            "https://eastus.adx.monitor.azure.com/subscriptions/11111111-2222-3333-4444-555555555555",
            "http://localhost:8080",
            "not an address",
        ] {
            assert_eq!(AzTarget::of_server(server, "rg"), None, "{server}");
        }
    }

    #[test]
    fn scripts_say_what_was_chosen() {
        let target = AzTarget::new("mycluster", "rg").unwrap();
        assert_eq!(autoscale_script(&target, 1, 4), None);
        assert_eq!(autoscale_script(&target, 5, 4), None);
        assert!(
            autoscale_script(&target, 2, 4)
                .unwrap()
                .contains("is-enabled=true minimum=2 maximum=4")
        );
        let resize = resize_script(&target, sku("Standard_E8as_v5+1TB_PS").unwrap(), 3);
        assert!(resize.contains("name=\"Standard_E8as_v5+1TB_PS\" capacity=3"));
        let arm: serde_json::Value =
            serde_json::from_str(&arm_fragment(&target, true, Some((2, 4)))).unwrap();
        assert_eq!(arm["properties"]["optimizedAutoscale"]["maximum"], 4);
        assert_eq!(arm["properties"]["enableAutoStop"], true);
    }
}
