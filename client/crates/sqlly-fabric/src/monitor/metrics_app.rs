//! Getting to the Microsoft Fabric Capacity Metrics app, and what to know
//! before trusting its numbers.
//! <https://learn.microsoft.com/en-us/fabric/enterprise/metrics-app>

use crate::model::{Inventory, ItemType, Workspace};

pub const INSTALL_URL: &str = "https://go.microsoft.com/fwlink/?linkid=2219875";
pub const DOCS_URL: &str = "https://learn.microsoft.com/en-us/fabric/enterprise/metrics-app";

/// Workspaces that hold the app's report. The app names its own workspace
/// and only workspace links are documented, so the workspace is the link.
pub fn app_workspaces(inventory: &Inventory) -> Vec<&Workspace> {
    inventory
        .workspaces
        .iter()
        .filter(|ws| {
            inventory.items_in(&ws.id).any(|item| {
                matches!(item.item_type, ItemType::Report | ItemType::SemanticModel)
                    && item
                        .display_name
                        .to_lowercase()
                        .contains("fabric capacity metrics")
            })
        })
        .collect()
}

/// The capacity's admin page. `None` for anything that is not an ID, so
/// nothing else can end up in the address.
pub fn capacity_admin_url(capacity_id: &str) -> Option<String> {
    let id = capacity_id.trim();
    let ok = !id.is_empty() && id.chars().all(|c| c.is_ascii_hexdigit() || c == '-');
    ok.then(|| format!("https://app.powerbi.com/admin-portal/capacities/{id}"))
}

/// Documented limits of the app's numbers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Caveat {
    /// Use shows up 10 to 15 minutes later.
    Delay,
    /// 14 days of compute, 30 of storage.
    ShortHistory,
    /// A moved item's total includes its use in the workspace it left.
    MovedItems,
    /// Names and new items refresh at midnight.
    NamesRefreshDaily,
    /// Its Operation Id is not a warehouse query's statement ID.
    NoQueryId,
    /// Other tools may not query its semantic model.
    ModelNotForOtherTools,
}

pub const CAVEATS: [Caveat; 6] = [
    Caveat::Delay,
    Caveat::ShortHistory,
    Caveat::MovedItems,
    Caveat::NamesRefreshDaily,
    Caveat::NoQueryId,
    Caveat::ModelNotForOtherTools,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_app_is_found_by_its_report() {
        let mut inv = crate::sample::sample_inventory(chrono::Utc::now());
        assert!(app_workspaces(&inv).is_empty());
        let report = inv
            .items
            .iter_mut()
            .find(|i| i.item_type == ItemType::Report)
            .unwrap();
        report.display_name = "Microsoft Fabric Capacity Metrics".into();
        let ws = report.key.workspace_id.clone();
        assert_eq!(app_workspaces(&inv)[0].id, ws);
    }

    #[test]
    fn only_an_id_goes_into_the_admin_link() {
        assert!(
            capacity_admin_url("0d6a3f81-7c2e-4b59-9a14-e3f8b2c6d047")
                .unwrap()
                .ends_with("d047")
        );
        assert_eq!(capacity_admin_url("x/../y"), None);
        assert_eq!(capacity_admin_url(""), None);
    }
}
