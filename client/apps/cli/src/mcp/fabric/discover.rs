//! MCP tools: finding Fabric items and the right way to connect to them.
//! All of them read; none opens a connection to an item.

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use sqlly_fabric::ResourceKey;
use sqlly_fabric::discover::catalog::CatalogQuery;
use sqlly_fabric::discover::onelake_endpoints::get_item_endpoints;
use sqlly_fabric::discover::report::{
    check_report, domains_report, endpoints_report, search_report, snapshots_report,
};
use sqlly_fabric::discover::sample;
use sqlly_fabric::plane::Plane;
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_inventory;

use super::{
    ReqwestFabricTransport, TokioSleeper, block_on_live, fabric_token, missing_credentials_message,
    run_live_fabric,
};

/// Results one tool call returns at most.
const MAX_HITS: usize = 200;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricCatalogSearchRequest {
    /// Text to look for in the names and descriptions of items and tables.
    pub text: String,
    /// Only these item types, such as `Lakehouse`, `Warehouse` or `Table`.
    pub types: Option<Vec<String>>,
    /// Only these workspace IDs (at most 12).
    pub workspace_ids: Option<Vec<String>>,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricItemEndpointsRequest {
    /// Workspace ID of the item.
    pub workspace_id: String,
    /// Item ID.
    pub item_id: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricDomainsRequest {
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricWarehouseSnapshotsRequest {
    /// Workspace ID to list the warehouse snapshots of.
    pub workspace_id: String,
    /// Use the built-in synthetic Larkspur sample tenant instead of live Fabric REST APIs.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricConnectionCheckRequest {
    /// A connection string (leave the password out), server name, or
    /// connection error message.
    pub text: String,
}

pub async fn handle_catalog_search(req: FabricCatalogSearchRequest) -> Result<String, String> {
    let query = CatalogQuery {
        text: req.text,
        item_types: req.types.unwrap_or_default(),
        workspace_ids: req.workspace_ids.unwrap_or_default(),
    };
    query.body().map_err(|e| e.to_string())?;
    if req.sample == Some(true) {
        let found = sample::sample_search(&sample_inventory(Utc::now()), &query);
        return Ok(search_report(&found).to_json().to_string());
    }
    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_catalog_search", false));
    }
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let found = FabricClient::new(&transport, &sleeper, &token)
                .search_catalog(&query, MAX_HITS)
                .await
                .map_err(|e| e.to_string())?;
            Ok(search_report(&found).to_json().to_string())
        })
    })
    .await
}

pub async fn handle_item_endpoints(req: FabricItemEndpointsRequest) -> Result<String, String> {
    let key = ResourceKey {
        workspace_id: req.workspace_id,
        item_id: req.item_id,
    };
    if req.sample == Some(true) {
        let found = sample::sample_item_endpoints(&sample_inventory(Utc::now()), &key)
            .ok_or("the sample tenant has no endpoints for that item")?;
        return Ok(endpoints_report(&found).to_json().to_string());
    }
    // This service takes a storage token, not the Fabric one.
    let token = std::env::var("ONELAKE_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or("fabric_item_endpoints: `ONELAKE_TOKEN` is not set. It needs a token for https://storage.azure.com. Pass `sample: true` to use the built-in sample tenant.")?;
    tokio::task::spawn_blocking(move || {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::for_plane(Plane::OneLake, &transport, &sleeper, &token);
            let found = get_item_endpoints(client, &key)
                .await
                .map_err(|e| e.to_string())?;
            Ok(endpoints_report(&found).to_json().to_string())
        })
    })
    .await
    .map_err(|e| format!("Fabric background task failed: {e}"))?
}

pub async fn handle_domains(req: FabricDomainsRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        let details = sample::sample_workspace_details(&sample_inventory(Utc::now()));
        let domains = sample::sample_domains();
        return Ok(domains_report(&details, Ok(&domains), true)
            .to_json()
            .to_string());
    }
    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_domains", false));
    }
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let client = FabricClient::new(&transport, &sleeper, &token);
            let workspaces = client
                .list_workspace_details()
                .await
                .map_err(|e| e.to_string())?;
            let report = match client.list_domains().await {
                Ok(domains) => domains_report(
                    &workspaces.items,
                    Ok(&domains.items),
                    workspaces.complete && domains.complete,
                ),
                Err(e) => {
                    let reason = e.to_string();
                    domains_report(&workspaces.items, Err(&reason), workspaces.complete)
                }
            };
            Ok(report.to_json().to_string())
        })
    })
    .await
}

pub async fn handle_warehouse_snapshots(
    req: FabricWarehouseSnapshotsRequest,
) -> Result<String, String> {
    if req.sample == Some(true) {
        let found = sample::sample_snapshots(Utc::now());
        return Ok(snapshots_report(&found, true).to_json().to_string());
    }
    if fabric_token().is_none() {
        return Err(missing_credentials_message(
            "fabric_warehouse_snapshots",
            false,
        ));
    }
    let workspace_id = req.workspace_id;
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let sleeper = TokioSleeper;
            let found = FabricClient::new(&transport, &sleeper, &token)
                .list_warehouse_snapshots(&workspace_id)
                .await
                .map_err(|e| e.to_string())?;
            Ok(snapshots_report(&found.items, found.complete)
                .to_json()
                .to_string())
        })
    })
    .await
}

pub async fn handle_connection_check(req: FabricConnectionCheckRequest) -> Result<String, String> {
    Ok(check_report(&req.text).to_json().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sample_answers_need_no_token_and_a_check_hides_the_password() {
        let found = handle_catalog_search(FabricCatalogSearchRequest {
            text: "orders".into(),
            types: Some(vec!["Table".into()]),
            workspace_ids: None,
            sample: Some(true),
        })
        .await
        .unwrap();
        assert!(found.contains("tables_read_only"));
        let checked = handle_connection_check(FabricConnectionCheckRequest {
            text: "Server=x.datawarehouse.fabric.microsoft.com;Password=hunter2".into(),
        })
        .await
        .unwrap();
        assert!(!checked.contains("hunter2") && checked.contains("no_catalog"));
    }
}
