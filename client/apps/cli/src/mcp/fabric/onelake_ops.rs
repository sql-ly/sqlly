//! MCP tools: mirroring status, storage use, lifecycle, retention and table metadata.
//!
//! All three only read. File contents are never returned, only names, sizes
//! and dates.

use chrono::Utc;
use schemars::JsonSchema;
use serde::Deserialize;
use sqlly_fabric::definition::decode_definition;
use sqlly_fabric::delta_log::LogLimits;
use sqlly_fabric::onelake::{BinaryReply, DFS_API_VERSION, OneLakeClient, OneLakeTransport};
use sqlly_fabric::onelake_ops::blob::BlobClient;
use sqlly_fabric::onelake_ops::browse::{BROWSE_PAGE_SIZE, browse_page};
use sqlly_fabric::onelake_ops::mirror_limits::{
    MirrorSource, evaluate, parse_facts, source_check_sql,
};
use sqlly_fabric::onelake_ops::report::{
    delta_sheet, folder_sheet, iceberg_sheet, lifecycle_sheet, limits_sheet, mirror_sheet,
    retention_sheet, shortcut_sheet, storage_sheet, tables_sheet,
};
use sqlly_fabric::onelake_ops::retention::{parse_mirror_settings, table_retention};
use sqlly_fabric::onelake_ops::sample;
use sqlly_fabric::onelake_ops::shortcuts::ShortcutInfo;
use sqlly_fabric::onelake_ops::storage::{Billing, measure_storage};
use sqlly_fabric::onelake_ops::tables_api::{TableApiClient, split_table_name};
use sqlly_fabric::onelake_ops::tiers::StoragePrices;
use sqlly_fabric::rest::FabricClient;
use sqlly_fabric::sample::sample_inventory;
use sqlly_fabric::table_health::{TABLE_CONCURRENCY, read_lakehouse};
use sqlly_fabric::{FactSource, Item, ItemType, ResourceKey};

use super::{
    MAX_PART_BYTES, ReqwestFabricTransport, TokioSleeper, block_on_live, fabric_token,
    missing_credentials_message, run_live_fabric,
};

/// Listing pages one storage call reads: 250,000 files.
const STORAGE_PAGES: usize = 50;
/// Largest reply read from OneLake.
const MAX_REPLY_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricMirroringRequest {
    /// Workspace ID from fabric_inventory. Optional with `sample`.
    pub workspace_id: Option<String>,
    /// Mirrored database ID from fabric_inventory. Optional with `sample`.
    pub item_id: Option<String>,
    /// Longest accepted gap in minutes. Default 60.
    pub max_lag_minutes: Option<u64>,
    /// Use the built-in sample tenant.
    pub sample: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricMirroringLimitsRequest {
    /// Where the source runs: `azure_sql_database`, `azure_sql_managed_instance`, `sql_server_2025` or `sql_server` (2016 to 2022).
    pub source: String,
    /// The check script's result as tab or comma separated text. Leave it out to get the script, which only reads catalog views.
    pub result: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum OneLakeView {
    /// One page of a folder: names, sizes and dates.
    Files,
    /// Live, soft-deleted and billed bytes.
    Storage,
    /// Shortcuts, their targets and who pays.
    Shortcuts,
    /// Tables, or one table's columns.
    Tables,
    /// How far back each table can be queried.
    Retention,
    /// The workspace's default tier, soft delete setting and lifecycle rules. Needs the workspace admin role.
    Lifecycle,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FabricOneLakeRequest {
    pub view: OneLakeView,
    /// Workspace ID from fabric_inventory. Optional with `sample`.
    pub workspace_id: Option<String>,
    /// Item ID from fabric_inventory. Not used by `lifecycle`; optional with `sample`.
    pub item_id: Option<String>,
    /// `files`: folder inside the item, such as `Files/raw`.
    pub path: Option<String>,
    /// `files`: the `next_page` value of the page before.
    pub next_page: Option<String>,
    /// `tables`: one table as `schema.table`.
    pub table: Option<String>,
    /// `tables`: show the table as Iceberg clients see it.
    pub iceberg: Option<bool>,
    /// Use the built-in sample tenant.
    pub sample: Option<bool>,
}

struct StorageTransport {
    client: reqwest::Client,
}

impl StorageTransport {
    fn new() -> Result<Self, String> {
        reqwest::Client::builder()
            .user_agent("sqlly-cli-mcp")
            // A redirect would carry the request to a host nobody checked.
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map(|client| Self { client })
            .map_err(|e| format!("failed to build HTTP client: {e}"))
    }
}

#[async_trait::async_trait(?Send)]
impl OneLakeTransport for StorageTransport {
    async fn get(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
    ) -> Result<BinaryReply, String> {
        self.get_capped(url, bearer, range, MAX_REPLY_BYTES).await
    }

    async fn get_capped(
        &self,
        url: &str,
        bearer: &str,
        range: Option<(u64, u64)>,
        max_bytes: u64,
    ) -> Result<BinaryReply, String> {
        let mut request = self
            .client
            .get(url)
            .bearer_auth(bearer)
            .header("x-ms-version", DFS_API_VERSION);
        if let Some((start, end)) = range {
            request = request.header("Range", format!("bytes={start}-{end}"));
        }
        let mut response = request
            .send()
            .await
            .map_err(|e| format!("OneLake request failed: {e}"))?;
        let status = response.status().as_u16();
        let headers = response
            .headers()
            .iter()
            .filter_map(|(k, v)| Some((k.as_str().to_string(), v.to_str().ok()?.to_string())))
            .collect();
        let max = usize::try_from(max_bytes.min(MAX_REPLY_BYTES)).unwrap_or(usize::MAX);
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("failed reading the OneLake reply: {e}"))?
        {
            let room = max.saturating_sub(body.len());
            body.extend_from_slice(&chunk[..chunk.len().min(room)]);
            if chunk.len() >= room {
                break;
            }
        }
        Ok(BinaryReply {
            status,
            headers,
            body,
        })
    }
}

fn onelake_token() -> Option<String> {
    std::env::var("ONELAKE_TOKEN")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

fn key(workspace_id: Option<&str>, item_id: Option<&str>) -> Result<ResourceKey, String> {
    let given = |v: Option<&str>, name: &str| {
        v.map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| format!("`{name}` is required"))
    };
    Ok(ResourceKey {
        workspace_id: given(workspace_id, "workspace_id")?,
        item_id: given(item_id, "item_id")?,
    })
}

/// The sample item with `item_id`, else the first `fallback` accepts.
fn sample_item(item_id: Option<&str>, fallback: impl Fn(&Item) -> bool) -> Result<Item, String> {
    let mut items = sample_inventory(Utc::now()).items;
    items.extend(sample::mirrors());
    let position = match item_id {
        Some(id) => items
            .iter()
            .position(|i| i.key.item_id.eq_ignore_ascii_case(id)),
        None => items.iter().position(fallback),
    };
    position
        .map(|ix| items.swap_remove(ix))
        .ok_or_else(|| "the sample tenant has no such item".to_string())
}

pub async fn handle_mirroring(req: FabricMirroringRequest) -> Result<String, String> {
    let max_lag = req.max_lag_minutes.unwrap_or(60).saturating_mul(60);
    if req.sample == Some(true) {
        let item = sample_item(req.item_id.as_deref(), |i| {
            i.item_type == ItemType::MirroredDatabase
        })?;
        let report = sample::mirror_report(&item.key, max_lag, Utc::now())
            .ok_or("that sample item is not a mirrored database")?;
        return Ok(mirror_sheet(&item.display_name, &report).to_json());
    }
    if fabric_token().is_none() {
        return Err(missing_credentials_message("fabric_mirroring", false));
    }
    let mirror = key(req.workspace_id.as_deref(), req.item_id.as_deref())?;
    run_live_fabric(move |token| {
        block_on_live(async move {
            let transport = ReqwestFabricTransport::new()?;
            let client = FabricClient::new(&transport, &TokioSleeper, &token);
            // Without the workspace the capacity's state stays unknown,
            // which the report says.
            let capacity = client.list_workspaces().await.ok().and_then(|l| {
                l.items
                    .into_iter()
                    .find(|w| w.id.eq_ignore_ascii_case(&mirror.workspace_id))
                    .and_then(|w| w.capacity_id)
            });
            let report = client
                .check_mirror(&mirror, capacity.as_deref(), max_lag, Utc::now())
                .await
                .map_err(|e| e.to_string())?;
            Ok(mirror_sheet(&mirror.item_id, &report).to_json())
        })
    })
    .await
}

pub async fn handle_mirroring_limits(req: FabricMirroringLimitsRequest) -> Result<String, String> {
    let source = match req.source.trim() {
        "azure_sql_database" => MirrorSource::AzureSqlDatabase,
        "azure_sql_managed_instance" => MirrorSource::AzureSqlManagedInstance,
        "sql_server_2025" => MirrorSource::SqlServer2025,
        "sql_server" => MirrorSource::SqlServerOlder,
        other => {
            return Err(format!(
                "unknown source `{other}`: use azure_sql_database, azure_sql_managed_instance, sql_server_2025 or sql_server"
            ));
        }
    };
    match req.result {
        None => Ok(source_check_sql(source)),
        Some(text) => {
            let facts = parse_facts(&text).map_err(|e| e.to_string())?;
            Ok(limits_sheet(&evaluate(source, &facts)).to_json())
        }
    }
}

fn table_name(req: &FabricOneLakeRequest) -> Result<Option<(String, String)>, String> {
    req.table
        .as_deref()
        .map(|t| {
            split_table_name(t)
                .map(|(s, n)| (s.to_string(), n.to_string()))
                .ok_or_else(|| "`table` must be a table name or schema.table".to_string())
        })
        .transpose()
}

pub async fn handle_onelake(req: FabricOneLakeRequest) -> Result<String, String> {
    if req.sample == Some(true) {
        return sample_onelake(&req);
    }
    let needs_storage = !matches!(req.view, OneLakeView::Shortcuts | OneLakeView::Lifecycle);
    let storage = onelake_token();
    if fabric_token().is_none() || (needs_storage && storage.is_none()) {
        return Err(missing_credentials_message("fabric_onelake", needs_storage));
    }
    let storage = storage.unwrap_or_default();
    run_live_fabric(move |token| {
        block_on_live(async move { live_onelake(&req, &token, &storage).await })
    })
    .await
}

/// Not `async`: the log reader's future is not `Send`, and the sample is all
/// in memory.
fn sample_onelake(req: &FabricOneLakeRequest) -> Result<String, String> {
    let now = Utc::now();
    let item = sample_item(req.item_id.as_deref(), |i| {
        i.item_type == ItemType::Lakehouse && !sample::shortcuts(&i.key).items.is_empty()
    })?;
    let name = item.display_name.as_str();
    let sheet = match req.view {
        OneLakeView::Files => folder_sheet(
            &sample::folder_page(
                &item.key,
                req.path.as_deref().unwrap_or_default(),
                BROWSE_PAGE_SIZE,
                req.next_page.as_deref(),
                now,
            )
            .map_err(|e| e.to_string())?,
        ),
        OneLakeView::Storage => storage_sheet(
            name,
            &sample::storage(&item, now),
            &StoragePrices::default(),
        ),
        OneLakeView::Shortcuts => {
            let list = sample::shortcuts(&item.key);
            let rows: Vec<_> = list.items.into_iter().map(|s| (s, None)).collect();
            shortcut_sheet(name, &item.key, &rows, list.complete)
        }
        OneLakeView::Tables => {
            let list = sample::tables(&item.key);
            match table_name(req)? {
                None => tables_sheet(name, &list.items, list.complete),
                Some((schema, table)) => {
                    let found = list
                        .items
                        .iter()
                        .find(|t| t.schema == schema && t.name == table)
                        .ok_or("the sample item has no such table")?;
                    if req.iceberg == Some(true) {
                        let d = sample::iceberg_table(&item.key, found, now)
                            .ok_or("the sample item has no such table")?;
                        iceberg_sheet(&found.display(), &d)
                    } else {
                        let d = sample::delta_table(&item.key, found, now)
                            .ok_or("the sample item has no such table")?;
                        delta_sheet(&found.display(), &d)
                    }
                }
            }
        }
        OneLakeView::Retention => {
            let store = sample::log_store(&item.key, now)
                .ok_or("this sample item has no tables with a Delta log")?;
            let health = futures::executor::block_on(read_lakehouse(
                &store,
                item.key.clone(),
                &LogLimits::default(),
                TABLE_CONCURRENCY,
                now,
                FactSource::SampleData,
                |_, _| {},
            ))
            .map_err(|e| e.to_string())?;
            let mirror = sample::mirror_settings(&item.key);
            retention_sheet(
                name,
                mirror.as_ref().map(Ok),
                &table_retention(&health, mirror.as_ref()),
                !health.is_partial(),
            )
        }
        OneLakeView::Lifecycle => lifecycle_sheet(&sample::settings(), Ok(&sample::rules())),
    };
    Ok(sheet.to_json())
}

async fn live_onelake(
    req: &FabricOneLakeRequest,
    fabric: &str,
    storage: &str,
) -> Result<String, String> {
    let now = Utc::now();
    let text = |e: sqlly_fabric::rest::ApiError| e.to_string();
    let transport = ReqwestFabricTransport::new()?;
    let client = FabricClient::new(&transport, &TokioSleeper, fabric);
    if matches!(req.view, OneLakeView::Lifecycle) {
        let workspace = req
            .workspace_id
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .ok_or("`workspace_id` is required")?;
        let settings = client.onelake_settings(workspace).await.map_err(text)?;
        let rules = client.lifecycle_rules(workspace).await.map_err(text)?;
        return Ok(lifecycle_sheet(&settings, Ok(&rules)).to_json());
    }
    let item = key(req.workspace_id.as_deref(), req.item_id.as_deref())?;
    let files = StorageTransport::new()?;
    let name = item.item_id.clone();
    // Mirrored data is billed differently, so the type has to be known.
    let item_type = async || {
        let items = client.list_items(&item.workspace_id).await.map_err(text)?;
        items
            .items
            .into_iter()
            .find(|i| i.key.item_id.eq_ignore_ascii_case(&item.item_id))
            .map(|i| i.item_type)
            .ok_or_else(|| "no item with that ID was found in the workspace".to_string())
    };
    let sheet = match req.view {
        OneLakeView::Files => {
            let store = OneLakeClient::new(&files, storage, item.clone());
            let page = browse_page(
                &store,
                req.path.as_deref().unwrap_or_default(),
                BROWSE_PAGE_SIZE,
                req.next_page.as_deref(),
            )
            .await
            .map_err(text)?;
            folder_sheet(&page)
        }
        OneLakeView::Storage => {
            let billing = Billing::of(&item_type().await?);
            let shortcuts = client
                .list_shortcut_infos(&item)
                .await
                .ok()
                .filter(|l| l.complete)
                .map(|l| l.items.iter().map(ShortcutInfo::full_path).collect());
            let report = measure_storage(
                &BlobClient::new(&files, storage, item.clone()),
                billing,
                shortcuts,
                STORAGE_PAGES,
                now,
                |_| {},
            )
            .await
            .map_err(text)?;
            storage_sheet(&name, &report, &StoragePrices::default())
        }
        OneLakeView::Shortcuts => {
            let list = client.list_shortcut_infos(&item).await.map_err(text)?;
            let rows: Vec<_> = list.items.into_iter().map(|s| (s, None)).collect();
            shortcut_sheet(&name, &item, &rows, list.complete)
        }
        OneLakeView::Tables => {
            let tables = TableApiClient::new(&files, storage, item.clone());
            match table_name(req)? {
                None => {
                    let list = tables.all_tables(|_, _| {}).await.map_err(text)?;
                    tables_sheet(&name, &list.items, list.complete)
                }
                Some((schema, table)) => {
                    let title = format!("{schema}.{table}");
                    if req.iceberg == Some(true) {
                        let d = tables.iceberg_table(&schema, &table).await.map_err(text)?;
                        iceberg_sheet(&title, &d)
                    } else {
                        let d = tables.delta_table(&schema, &table).await.map_err(text)?;
                        delta_sheet(&title, &d)
                    }
                }
            }
        }
        OneLakeView::Retention => {
            let mirror = if item_type().await? == ItemType::MirroredDatabase {
                let raw = client.get_definition(&item).await.map_err(text)?;
                Some(
                    parse_mirror_settings(&decode_definition(&raw, MAX_PART_BYTES))
                        .map_err(text)?,
                )
            } else {
                None
            };
            let store = OneLakeClient::new(&files, storage, item.clone());
            let health = read_lakehouse(
                &store,
                item.clone(),
                &LogLimits::default(),
                TABLE_CONCURRENCY,
                now,
                FactSource::DeltaLog,
                |_, _| {},
            )
            .await
            .map_err(text)?;
            retention_sheet(
                &name,
                mirror.as_ref().map(Ok),
                &table_retention(&health, mirror.as_ref()),
                !health.is_partial(),
            )
        }
        OneLakeView::Lifecycle => return Err("`lifecycle` was answered above".into()),
    };
    Ok(sheet.to_json())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(view: OneLakeView) -> FabricOneLakeRequest {
        FabricOneLakeRequest {
            view,
            workspace_id: None,
            item_id: None,
            path: None,
            next_page: None,
            table: None,
            iceberg: None,
            sample: Some(true),
        }
    }

    #[tokio::test]
    async fn every_view_answers_for_the_sample() {
        for view in [
            OneLakeView::Files,
            OneLakeView::Storage,
            OneLakeView::Shortcuts,
            OneLakeView::Tables,
            OneLakeView::Retention,
            OneLakeView::Lifecycle,
        ] {
            let out = handle_onelake(request(view)).await.unwrap();
            assert!(serde_json::from_str::<serde_json::Value>(&out).is_ok());
        }
        let out = handle_onelake(request(OneLakeView::Shortcuts))
            .await
            .unwrap();
        assert!(out.contains("not_tested") && !out.contains("folder_listed\","));
    }

    #[tokio::test]
    async fn mirroring_answers_for_the_sample_and_the_script_needs_no_account() {
        let out = handle_mirroring(FabricMirroringRequest {
            workspace_id: None,
            item_id: None,
            max_lag_minutes: None,
            sample: Some(true),
        })
        .await
        .unwrap();
        assert!(out.contains("running_but_stalled"));
        let limits = |source: &str| FabricMirroringLimitsRequest {
            source: source.into(),
            result: None,
        };
        assert!(
            handle_mirroring_limits(limits("sql_server"))
                .await
                .unwrap()
                .contains("sys.databases")
        );
        assert!(handle_mirroring_limits(limits("oracle")).await.is_err());
    }
}
