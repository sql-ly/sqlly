//! MCP tools: model refreshes, statistics and Direct Lake checks. All read
//! only: a refresh is started from the app or the command line, where a
//! person confirms it.

use schemars::JsonSchema;
use serde::Deserialize;
use sqlly_fabric::ResourceKey;
use sqlly_fabric::models::refreshes::{HISTORY_ENTRIES, counted_last_day};
use sqlly_fabric::models::sample as sample_models;
use sqlly_fabric::plane::Plane;
use sqlly_fabric::rest::{ApiError, FabricClient, Listing};

use super::{ReqwestFabricTransport, TokioSleeper, block_on_live};

/// Request of `fabric_model_refreshes` and `fabric_model_direct_lake_status`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricModelRequest {
    /// Read the built-in sample tenant instead of a live one.
    pub sample: Option<bool>,
    /// Workspace ID. Required unless `sample` is true.
    pub workspace_id: Option<String>,
    /// Semantic model ID. Required unless `sample` is true.
    pub model_id: Option<String>,
}

/// Request of `fabric_capacity_refreshes`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricCapacityRefreshesRequest {
    /// Read the built-in sample tenant instead of a live one.
    pub sample: Option<bool>,
    /// Capacity ID. Required unless `sample` is true.
    pub capacity_id: Option<String>,
}

fn given(value: Option<String>, tool: &str, name: &str) -> Result<String, String> {
    value
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
        .ok_or_else(|| format!("{tool}: pass `{name}`, or `sample: true` for the sample tenant"))
}

impl FabricModelRequest {
    fn key(self, tool: &str) -> Result<ResourceKey, String> {
        if self.sample == Some(true) {
            return Ok(sample_models::sample_model_key());
        }
        Ok(ResourceKey {
            workspace_id: given(self.workspace_id, tool, "workspace_id")?,
            item_id: given(self.model_id, tool, "model_id")?,
        })
    }
}

/// Runs one Power BI read with the token from `POWERBI_TOKEN`. These calls
/// need another token than the Fabric ones.
async fn read_power_bi<T: Send + 'static>(
    tool: &str,
    read: impl AsyncFnOnce(
        FabricClient<'_, ReqwestFabricTransport, TokioSleeper>,
    ) -> Result<T, ApiError>
    + Send
    + 'static,
) -> Result<T, String> {
    let token = std::env::var("POWERBI_TOKEN")
        .ok()
        .map(|t| t.trim().to_string())
        .filter(|t| !t.is_empty())
        .ok_or_else(|| {
            format!(
                "{tool}: `POWERBI_TOKEN` is not set. Set it in the MCP server environment (scope {}), or pass `sample: true`.",
                Plane::PowerBi.scope()
            )
        })?;
    tokio::task::spawn_blocking(move || {
        let transport = ReqwestFabricTransport::new()?;
        block_on_live(async {
            let client = FabricClient::for_plane(Plane::PowerBi, &transport, &TokioSleeper, &token);
            read(client).await.map_err(|e| e.to_string())
        })
    })
    .await
    .map_err(|e| format!("{tool}: background task failed: {e}"))?
}

fn to_json(value: &serde_json::Value) -> Result<String, String> {
    serde_json::to_string_pretty(value).map_err(|e| e.to_string())
}

pub async fn handle_model_refreshes(req: FabricModelRequest) -> Result<String, String> {
    const TOOL: &str = "fabric_model_refreshes";
    let sample = req.sample == Some(true);
    let key = req.key(TOOL)?;
    let now = chrono::Utc::now();
    let history = if sample {
        sample_models::sample_refresh_history(&key, now)
    } else {
        read_power_bi(TOOL, async move |client| {
            client.model_refresh_history(&key).await
        })
        .await?
    };
    to_json(&serde_json::json!({
        "sample": sample,
        "read_at": now,
        "history_limit": HISTORY_ENTRIES,
        "counted_in_last_24_hours": counted_last_day(&history, now),
        "refreshes": history,
    }))
}

pub async fn handle_model_direct_lake_status(req: FabricModelRequest) -> Result<String, String> {
    const TOOL: &str = "fabric_model_direct_lake_status";
    let sample = req.sample == Some(true);
    let key = req.key(TOOL)?;
    let tables = if sample {
        sample_models::sample_table_traits()
    } else {
        read_power_bi(TOOL, async move |client| {
            client.model_table_traits(&key).await
        })
        .await?
    };
    let tables: Vec<serde_json::Value> = tables
        .iter()
        .map(|t| {
            serde_json::json!({
                "table": t.table,
                "falls_back": t.falls_back(),
                "service_reason": t.fallback,
            })
        })
        .collect();
    to_json(&serde_json::json!({
        "sample": sample,
        "read_at": chrono::Utc::now(),
        "tables": tables,
    }))
}

pub async fn handle_capacity_refreshes(
    req: FabricCapacityRefreshesRequest,
) -> Result<String, String> {
    const TOOL: &str = "fabric_capacity_refreshes";
    let sample = req.sample == Some(true);
    let now = chrono::Utc::now();
    let listing = if sample {
        Listing {
            items: sample_models::sample_refreshables(now),
            complete: true,
        }
    } else {
        let capacity = given(req.capacity_id, TOOL, "capacity_id")?;
        read_power_bi(TOOL, async move |client| {
            client.capacity_refreshables(&capacity).await
        })
        .await?
    };
    to_json(&serde_json::json!({
        "sample": sample,
        "read_at": now,
        "covers_days": 7,
        "complete": listing.complete,
        "models": listing.items,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(sample: bool) -> FabricModelRequest {
        FabricModelRequest {
            sample: Some(sample),
            workspace_id: None,
            model_id: None,
        }
    }

    #[tokio::test]
    async fn the_sample_answers_and_says_it_is_a_sample() {
        let capacity = FabricCapacityRefreshesRequest {
            sample: Some(true),
            capacity_id: None,
        };
        for out in [
            handle_model_refreshes(request(true)).await.unwrap(),
            handle_model_direct_lake_status(request(true))
                .await
                .unwrap(),
            handle_capacity_refreshes(capacity).await.unwrap(),
        ] {
            let v: serde_json::Value = serde_json::from_str(&out).unwrap();
            assert_eq!(v["sample"], true);
        }
    }

    #[tokio::test]
    async fn a_live_read_names_what_is_missing() {
        let error = handle_model_refreshes(request(false)).await.unwrap_err();
        assert!(error.contains("workspace_id"), "{error}");
    }
}
