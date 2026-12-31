//! Discover's view of the built-in sample tenant.

use chrono::{DateTime, Duration, Utc};

use super::catalog::{CatalogHit, CatalogQuery, CatalogRef, CatalogResult};
use super::onelake_endpoints::{Engine, EngineEndpoint, ItemEndpoints};
use super::snapshots::WarehouseSnapshot;
use super::workspaces::{Domain, WorkspaceDetail, WorkspaceIdentity};
use crate::endpoint::EndpointLookup;
use crate::model::{Inventory, ItemType, ResourceKey};
use crate::sample::{
    CAPACITY, DEV_GOLD, DEV_WAREHOUSE, WS_DEV, WS_FINANCE, WS_PROD, WS_RT, sample_endpoint,
};

const DOMAIN_RETAIL: &str = "7d0c1b2a-0001-4c3d-9e8f-1a2b3c4d5e01";
const DOMAIN_SALES: &str = "7d0c1b2a-0002-4c3d-9e8f-1a2b3c4d5e02";
const DOMAIN_FINANCE: &str = "7d0c1b2a-0003-4c3d-9e8f-1a2b3c4d5e03";

/// The sample tables the catalog knows, all in the Dev gold lakehouse.
const TABLES: [&str; 3] = ["orders", "customers", "order_lines"];

/// Items and tables whose name or description contains the search text.
pub fn sample_search(inventory: &Inventory, query: &CatalogQuery) -> CatalogResult {
    let needle = query.text.trim().to_lowercase();
    let wanted = |t: &str| {
        query.item_types.is_empty() || query.item_types.iter().any(|x| x.eq_ignore_ascii_case(t))
    };
    let workspace = |id: &str| {
        inventory.workspace(id).map(|w| CatalogRef {
            id: w.id.clone(),
            name: w.display_name.clone(),
            item_type: None,
        })
    };
    let in_scope =
        |ws: &str| query.workspace_ids.is_empty() || query.workspace_ids.iter().any(|w| w == ws);
    let mut hits: Vec<CatalogHit> = inventory
        .items
        .iter()
        .filter(|i| {
            wanted(i.item_type.api_name())
                && in_scope(&i.key.workspace_id)
                && (i.display_name.to_lowercase().contains(&needle)
                    || i.description
                        .as_deref()
                        .is_some_and(|d| d.to_lowercase().contains(&needle)))
        })
        .map(|i| CatalogHit {
            id: i.key.item_id.clone(),
            name: i.display_name.clone(),
            description: i.description.clone(),
            item_type: i.item_type.api_name().to_string(),
            entry_type: "FabricItem".into(),
            workspace: workspace(&i.key.workspace_id),
            parent: None,
            endorsement: (i.key.item_id == DEV_GOLD).then(|| "Certified".to_string()),
            sensitivity_label: (i.key.workspace_id == WS_FINANCE)
                .then(|| "Confidential".to_string()),
        })
        .collect();
    if wanted("Table") && in_scope(WS_DEV) {
        let parent = inventory
            .items
            .iter()
            .find(|i| i.key.item_id == DEV_GOLD)
            .map(|i| CatalogRef {
                id: i.key.item_id.clone(),
                name: i.display_name.clone(),
                item_type: Some(i.item_type.api_name().to_string()),
            });
        hits.extend(
            TABLES
                .iter()
                .filter(|t| t.contains(&needle))
                .map(|t| CatalogHit {
                    id: format!("dbo/{t}"),
                    name: (*t).to_string(),
                    description: None,
                    item_type: "Table".into(),
                    entry_type: "Object".into(),
                    workspace: workspace(WS_DEV),
                    parent: parent.clone(),
                    endorsement: None,
                    sensitivity_label: None,
                }),
        );
    }
    CatalogResult {
        approx_total: Some(hits.len() as u64),
        hits,
        complete: true,
    }
}

pub fn sample_domains() -> Vec<Domain> {
    let domain = |id: &str, name: &str, parent: Option<&str>| Domain {
        id: id.into(),
        name: name.into(),
        parent_id: parent.map(str::to_string),
    };
    vec![
        domain(DOMAIN_RETAIL, "Retail", None),
        domain(DOMAIN_SALES, "Sales", Some(DOMAIN_RETAIL)),
        domain(DOMAIN_FINANCE, "Finance", None),
    ]
}

pub fn sample_workspace_details(inventory: &Inventory) -> Vec<WorkspaceDetail> {
    inventory
        .workspaces
        .iter()
        .map(|w| {
            let (domain, region) = match w.id.as_str() {
                WS_DEV | WS_PROD => (Some(DOMAIN_SALES), "West US 2"),
                WS_FINANCE => (Some(DOMAIN_FINANCE), "North Europe"),
                WS_RT => (Some(DOMAIN_RETAIL), "West US 2"),
                _ => (None, "West US 2"),
            };
            WorkspaceDetail {
                id: w.id.clone(),
                name: w.display_name.clone(),
                domain_id: domain.map(str::to_string),
                region: Some(region.to_string()),
                capacity_id: Some(CAPACITY.to_string()),
                api_endpoint: super::host::private_api_host(&w.id).map(|h| format!("https://{h}")),
                dfs_endpoint: super::host::private_onelake_host(&w.id)
                    .map(|h| format!("https://{h}")),
                identity: (w.id == WS_PROD).then(|| WorkspaceIdentity {
                    application_id: "3e5f7a90-0001-4b6c-8d2e-9f0a1b2c3d01".into(),
                    service_principal_id: Some("3e5f7a90-0002-4b6c-8d2e-9f0a1b2c3d02".into()),
                }),
            }
        })
        .collect()
}

pub fn sample_snapshots(now: DateTime<Utc>) -> Vec<WarehouseSnapshot> {
    let snapshot = |id: &str, name: &str, days: i64| WarehouseSnapshot {
        key: ResourceKey {
            workspace_id: WS_DEV.into(),
            item_id: id.into(),
        },
        name: name.into(),
        description: None,
        parent_warehouse_id: Some(DEV_WAREHOUSE.into()),
        as_of: Some(now - Duration::days(days)),
    };
    vec![
        snapshot(
            "1a2b3c4d-0101-4a1b-8c2d-3e4f5a6b7d01",
            "SalesWarehouse_Yesterday",
            1,
        ),
        snapshot(
            "1a2b3c4d-0102-4a1b-8c2d-3e4f5a6b7d02",
            "SalesWarehouse_MonthEnd",
            27,
        ),
    ]
}

/// The published endpoints of a sample item, built from the sample SQL and
/// Kusto endpoints. `None` for items the sample has no endpoint for.
pub fn sample_item_endpoints(inventory: &Inventory, key: &ResourceKey) -> Option<ItemEndpoints> {
    let item = inventory.items.iter().find(|i| &i.key == key)?;
    let Ok(EndpointLookup::Sql(sql)) = sample_endpoint(key)? else {
        return None;
    };
    let mut engines = vec![Engine {
        name: "SQL".into(),
        description: Some("Query with T-SQL".into()),
        recommended: true,
        endpoints: vec![EngineEndpoint {
            kind: "SQLConnectionString".into(),
            address: sql.host,
            audience: Some("https://database.windows.net".into()),
            description: None,
            database: Some(sql.database),
            port: Some(sql.port),
        }],
        mcp_servers: Vec::new(),
    }];
    if item.item_type == ItemType::Lakehouse {
        engines.push(Engine {
            name: "OneLake".into(),
            description: Some("Read files and Delta tables".into()),
            recommended: false,
            endpoints: vec![EngineEndpoint {
                kind: "Dfs".into(),
                address: format!(
                    "https://onelake.dfs.fabric.microsoft.com/{}/{}",
                    key.workspace_id, key.item_id
                ),
                audience: Some("https://storage.azure.com".into()),
                description: None,
                database: None,
                port: None,
            }],
            mcp_servers: Vec::new(),
        });
    }
    Some(ItemEndpoints {
        item_name: item.display_name.clone(),
        item_type: item.item_type.api_name().to_string(),
        schema_enabled: (item.item_type == ItemType::Lakehouse).then_some(true),
        default_schema: Some("dbo".into()),
        engines,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::discover::workspaces::group_by_domain;
    use crate::sample::sample_inventory;

    fn inventory() -> Inventory {
        sample_inventory(DateTime::from_timestamp(1_790_000_000, 0).unwrap())
    }

    #[test]
    fn the_sample_shows_items_tables_and_filters() {
        let inv = inventory();
        let search = |text: &str, types: &[&str]| {
            sample_search(
                &inv,
                &CatalogQuery {
                    text: text.into(),
                    item_types: types.iter().map(|t| t.to_string()).collect(),
                    workspace_ids: Vec::new(),
                },
            )
            .hits
        };
        let orders = search("orders", &["Table"]);
        assert_eq!(orders.len(), 1);
        assert_eq!(orders[0].item().unwrap().key.item_id, DEV_GOLD);
        assert!(!search("sales", &[]).is_empty());
        assert!(search("no such thing", &[]).is_empty());
    }

    #[test]
    fn the_sample_groups_by_domain_and_has_one_identity() {
        let details = sample_workspace_details(&inventory());
        assert!(group_by_domain(&details, &sample_domains()).len() >= 2);
        assert_eq!(details.iter().filter(|d| d.identity.is_some()).count(), 1);
    }

    #[test]
    fn a_sample_lakehouse_publishes_a_recommended_sql_endpoint() {
        let key = ResourceKey {
            workspace_id: WS_DEV.into(),
            item_id: DEV_GOLD.into(),
        };
        let e = sample_item_endpoints(&inventory(), &key).unwrap();
        assert_eq!(e.recommended().unwrap().name, "SQL");
        assert!(e.sql().is_some());
    }
}
