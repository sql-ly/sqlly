//! Fabric workspace metadata and OneLake extras:
//! - Workspace folders (`GET /v1/workspaces/{ws}/folders`)
//! - Capacities (`GET /v1/capacities`)
//! - Workspace Git integration connection & status (`git/connection`, `git/status`)
//! - OneLake shortcuts (`GET /v1/workspaces/{ws}/items/{item}/shortcuts`)
//! - Read-only OneLake `Files/` browser helpers over [`LogStore`].

use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::delta_log::{LogEntry, LogListing, LogStore};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, encode_path_segment, json_str,
    non_empty,
};

/// One folder inside a Fabric workspace (`GET /v1/workspaces/{ws}/folders`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceFolder {
    pub id: String,
    pub display_name: String,
    pub workspace_id: String,
    pub parent_folder_id: Option<String>,
}

/// Resolves the slash-delimited folder path for `folder_id` (e.g.
/// `"Finance / Reporting"`), guarding against cycles.
pub fn folder_path(folder_id: &str, folders: &[WorkspaceFolder]) -> Option<String> {
    let by_id: HashMap<&str, &WorkspaceFolder> =
        folders.iter().map(|f| (f.id.as_str(), f)).collect();
    let mut parts = Vec::new();
    let mut cur = Some(folder_id);
    let mut depth = 0usize;
    while let Some(id) = cur {
        if depth >= 32 {
            break;
        }
        depth += 1;
        let Some(f) = by_id.get(id) else {
            break;
        };
        parts.push(f.display_name.as_str());
        cur = f.parent_folder_id.as_deref();
    }
    if parts.is_empty() {
        return None;
    }
    parts.reverse();
    Some(parts.join(" / "))
}

/// One Fabric capacity visible to the signed-in principal (`GET /v1/capacities`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capacity {
    pub id: String,
    pub display_name: String,
    pub sku: String,
    pub region: String,
    pub state: String,
}

/// Workspace Git connection state (`GET /v1/workspaces/{ws}/git/connection`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitConnection {
    pub workspace_id: String,
    /// `NotConnected`, `Connected`, `ConnectedAndInitialized`, etc.
    pub connection_state: String,
    pub provider_type: Option<String>,
    pub organization_name: Option<String>,
    pub project_name: Option<String>,
    pub repository_name: Option<String>,
    pub branch_name: Option<String>,
    pub directory_name: Option<String>,
}

impl GitConnection {
    pub fn is_connected(&self) -> bool {
        !self.connection_state.eq_ignore_ascii_case("NotConnected")
            && !self.connection_state.is_empty()
    }

    pub fn summary(&self) -> String {
        if !self.is_connected() {
            return "Not connected".into();
        }
        let repo = self.repository_name.as_deref().unwrap_or("repository");
        let branch = self.branch_name.as_deref().unwrap_or("?");
        match self.directory_name.as_deref().filter(|d| !d.is_empty()) {
            Some(dir) => format!("{repo} ({branch}, {dir})"),
            None => format!("{repo} ({branch})"),
        }
    }
}

/// One uncommitted or incoming Git change in a workspace (`GET …/git/status`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitChange {
    pub item_id: Option<String>,
    pub display_name: String,
    pub item_type: String,
    pub workspace_change: Option<String>,
    pub remote_change: Option<String>,
    pub conflict_type: Option<String>,
}

/// Workspace Git status snapshot (`GET /v1/workspaces/{ws}/git/status`).
#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GitStatus {
    pub workspace_head: Option<String>,
    pub remote_commit_hash: Option<String>,
    pub changes: Vec<GitChange>,
}

/// One OneLake shortcut defined on an item
/// (`GET /v1/workspaces/{ws}/items/{item}/shortcuts`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortcut {
    pub name: String,
    /// Path inside the item, e.g. `"Tables"` or `"Files/raw"`.
    pub path: String,
    /// Target type: `"oneLake"`, `"adlsGen2"`, `"amazonS3"`, `"dataverse"`,
    /// `"googleCloudStorage"`, `"s3Compatible"`, etc.
    pub target_kind: String,
    /// Human-readable target location (workspace/item/path or external URL).
    pub target_summary: String,
}

pub fn parse_folders_page(
    body: &str,
    workspace_id: &str,
) -> Result<Page<WorkspaceFolder>, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("folders response is not JSON: {e}")))?;
    let list = v
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("folders response has no value list".into()))?;
    let items = list
        .iter()
        .filter_map(|f| {
            Some(WorkspaceFolder {
                id: non_empty(json_str(f, "id"))?,
                display_name: json_str(f, "displayName").unwrap_or_default(),
                workspace_id: non_empty(json_str(f, "workspaceId"))
                    .unwrap_or_else(|| workspace_id.to_string()),
                parent_folder_id: non_empty(json_str(f, "parentFolderId")),
            })
        })
        .collect();
    Ok(Page {
        items,
        continuation_token: non_empty(json_str(&v, "continuationToken")),
        continuation_uri: non_empty(json_str(&v, "continuationUri")),
    })
}

pub fn parse_capacities_page(body: &str) -> Result<Page<Capacity>, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("capacities response is not JSON: {e}")))?;
    let list = v
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("capacities response has no value list".into()))?;
    let items = list
        .iter()
        .filter_map(|c| {
            Some(Capacity {
                id: non_empty(json_str(c, "id"))?,
                display_name: json_str(c, "displayName").unwrap_or_default(),
                sku: json_str(c, "sku").unwrap_or_default(),
                region: json_str(c, "region").unwrap_or_default(),
                state: json_str(c, "state").unwrap_or_default(),
            })
        })
        .collect();
    Ok(Page {
        items,
        continuation_token: non_empty(json_str(&v, "continuationToken")),
        continuation_uri: non_empty(json_str(&v, "continuationUri")),
    })
}

pub fn parse_git_connection(body: &str, workspace_id: &str) -> Result<GitConnection, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("git connection is not JSON: {e}")))?;
    let details = v.get("gitProviderDetails");
    Ok(GitConnection {
        workspace_id: workspace_id.to_string(),
        connection_state: json_str(&v, "gitConnectionState").unwrap_or_default(),
        provider_type: details.and_then(|d| non_empty(json_str(d, "gitProviderType"))),
        organization_name: details.and_then(|d| non_empty(json_str(d, "organizationName"))),
        project_name: details.and_then(|d| non_empty(json_str(d, "projectName"))),
        repository_name: details.and_then(|d| non_empty(json_str(d, "repositoryName"))),
        branch_name: details.and_then(|d| non_empty(json_str(d, "branchName"))),
        directory_name: details.and_then(|d| non_empty(json_str(d, "directoryName"))),
    })
}

pub fn parse_git_status(body: &str) -> Result<GitStatus, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("git status is not JSON: {e}")))?;
    let changes = v
        .get("changes")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| {
                    let meta = c.get("itemMetadata");
                    GitChange {
                        item_id: meta
                            .and_then(|m| m.get("itemIdentifier"))
                            .and_then(|id| non_empty(json_str(id, "objectId"))),
                        display_name: meta
                            .and_then(|m| json_str(m, "displayName"))
                            .unwrap_or_default(),
                        item_type: meta
                            .and_then(|m| json_str(m, "itemType"))
                            .unwrap_or_default(),
                        workspace_change: non_empty(json_str(c, "workspaceChange")),
                        remote_change: non_empty(json_str(c, "remoteChange")),
                        conflict_type: non_empty(json_str(c, "conflictType")),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Ok(GitStatus {
        workspace_head: non_empty(json_str(&v, "workspaceHead")),
        remote_commit_hash: non_empty(json_str(&v, "remoteCommitHash")),
        changes,
    })
}

pub fn parse_shortcuts_page(body: &str) -> Result<Page<Shortcut>, ApiError> {
    let v: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("shortcuts response is not JSON: {e}")))?;
    let list = v
        .get("value")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("shortcuts response has no value list".into()))?;
    let items = list
        .iter()
        .filter_map(|s| {
            let name = non_empty(json_str(s, "name"))?;
            let path = json_str(s, "path").unwrap_or_default();
            let (target_kind, target_summary) = summarize_shortcut_target(s.get("target"));
            Some(Shortcut {
                name,
                path,
                target_kind,
                target_summary,
            })
        })
        .collect();
    Ok(Page {
        items,
        continuation_token: non_empty(json_str(&v, "continuationToken")),
        continuation_uri: non_empty(json_str(&v, "continuationUri")),
    })
}

fn summarize_shortcut_target(target: Option<&Value>) -> (String, String) {
    let Some(t) = target.and_then(Value::as_object) else {
        return ("unknown".into(), String::new());
    };
    let kind = t
        .get("type")
        .and_then(Value::as_str)
        .map(str::to_string)
        .or_else(|| {
            t.keys()
                .find(|k| *k != "type" && t.get(*k).is_some_and(Value::is_object))
                .cloned()
        })
        .unwrap_or_else(|| "unknown".into());
    if let Some(ol) = t.get("oneLake").and_then(Value::as_object) {
        let ws = ol.get("workspaceId").and_then(Value::as_str).unwrap_or("");
        let item = ol.get("itemId").and_then(Value::as_str).unwrap_or("");
        let path = ol.get("path").and_then(Value::as_str).unwrap_or("");
        return (kind, format!("onelake://{ws}/{item}/{path}"));
    }
    for key in [
        "adlsGen2",
        "amazonS3",
        "googleCloudStorage",
        "s3Compatible",
        "dataverse",
    ] {
        if let Some(obj) = t.get(key).and_then(Value::as_object) {
            let loc = obj.get("location").and_then(Value::as_str).unwrap_or("");
            let sub = obj
                .get("subpath")
                .or_else(|| obj.get("environmentDomain"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let summary = if sub.is_empty() {
                loc.to_string()
            } else {
                format!("{loc}/{sub}")
            };
            return (kind, summary);
        }
    }
    (kind, String::new())
}

// ---- FabricClient methods ---------------------------------------------------

impl<'a, T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'a, T, S> {
    /// Lists folders inside a workspace (`GET /v1/workspaces/{ws}/folders`).
    pub async fn list_folders(
        &self,
        workspace_id: &str,
    ) -> Result<Listing<WorkspaceFolder>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/folders",
            self.base(),
            encode_path_segment(workspace_id)
        );
        let ws = workspace_id.to_string();
        self.list_paged(url, move |body| parse_folders_page(body, &ws))
            .await
    }

    /// Lists Fabric capacities (`GET /v1/capacities`).
    pub async fn list_capacities(&self) -> Result<Listing<Capacity>, ApiError> {
        let url = format!("{}/capacities", self.base());
        self.list_paged(url, parse_capacities_page).await
    }

    /// Reads a workspace's Git connection (`GET /v1/workspaces/{ws}/git/connection`).
    pub async fn get_git_connection(&self, workspace_id: &str) -> Result<GitConnection, ApiError> {
        let url = format!(
            "{}/workspaces/{}/git/connection",
            self.base(),
            encode_path_segment(workspace_id)
        );
        let reply = self.get_ok(&url).await?;
        parse_git_connection(&reply.body, workspace_id)
    }

    /// Reads a workspace's Git status (`GET /v1/workspaces/{ws}/git/status`).
    pub async fn get_git_status(&self, workspace_id: &str) -> Result<GitStatus, ApiError> {
        let url = format!(
            "{}/workspaces/{}/git/status",
            self.base(),
            encode_path_segment(workspace_id)
        );
        let reply = self.get_ok(&url).await?;
        parse_git_status(&reply.body)
    }

    /// Lists OneLake shortcuts on an item (`GET /v1/workspaces/{ws}/items/{item}/shortcuts`).
    pub async fn list_shortcuts(
        &self,
        workspace_id: &str,
        item_id: &str,
    ) -> Result<Listing<Shortcut>, ApiError> {
        let url = format!(
            "{}/workspaces/{}/items/{}/shortcuts",
            self.base(),
            encode_path_segment(workspace_id),
            encode_path_segment(item_id)
        );
        self.list_paged(url, parse_shortcuts_page).await
    }
}

// ---- OneLake Files/ browser -------------------------------------------------

/// Validates and normalizes a relative subpath inside an item's `Files/` root.
/// Rejects `..` traversal or backslash segments.
pub fn normalize_files_path(subpath: &str) -> Result<String, ApiError> {
    let trimmed = subpath.trim().trim_matches('/');
    if trimmed.is_empty() {
        return Ok("Files".into());
    }
    let rel = trimmed.strip_prefix("Files/").unwrap_or(trimmed);
    if rel == "Files" {
        return Ok("Files".into());
    }
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." || seg.contains('\\') {
            return Err(ApiError::InvalidResponse(format!(
                "invalid OneLake Files path: {subpath}"
            )));
        }
    }
    Ok(format!("Files/{rel}"))
}

/// Lists direct children under `Files/` (or `Files/<subpath>`) in an item's
/// OneLake store, directories first then files sorted by name.
pub async fn list_onelake_files<S: LogStore + ?Sized>(
    store: &S,
    subpath: &str,
) -> Result<LogListing, ApiError> {
    let dir = normalize_files_path(subpath)?;
    let mut listing = store.list(&dir).await?;
    listing.entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.file_name().cmp(b.file_name()))
    });
    Ok(listing)
}

/// Reads a bounded prefix of a file under `Files/` for read-only preview.
pub async fn read_onelake_file_preview<S: LogStore + ?Sized>(
    store: &S,
    subpath: &str,
    max_bytes: u64,
) -> Result<Vec<u8>, ApiError> {
    let path = normalize_files_path(subpath)?;
    if path == "Files" {
        return Err(ApiError::InvalidResponse(
            "cannot preview the Files/ root directory".into(),
        ));
    }
    store.read(&path, Some(max_bytes)).await
}

/// Summarizes a `LogListing` entry list as `(folders, files, total_bytes)`.
pub fn summarize_entries(entries: &[LogEntry]) -> (usize, usize, u64) {
    let mut dirs = 0usize;
    let mut files = 0usize;
    let mut bytes = 0u64;
    for e in entries {
        if e.is_dir {
            dirs += 1;
        } else {
            files += 1;
            bytes = bytes.saturating_add(e.size);
        }
    }
    (dirs, files, bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::delta_log::MemoryLogStore;

    #[test]
    fn resolves_nested_folder_paths_and_guards_cycles() {
        let folders = vec![
            WorkspaceFolder {
                id: "f1".into(),
                display_name: "Finance".into(),
                workspace_id: "ws".into(),
                parent_folder_id: None,
            },
            WorkspaceFolder {
                id: "f2".into(),
                display_name: "Reporting".into(),
                workspace_id: "ws".into(),
                parent_folder_id: Some("f1".into()),
            },
        ];
        assert_eq!(
            folder_path("f2", &folders).as_deref(),
            Some("Finance / Reporting")
        );
        assert_eq!(folder_path("missing", &folders), None);

        let cyclic = vec![
            WorkspaceFolder {
                id: "a".into(),
                display_name: "A".into(),
                workspace_id: "ws".into(),
                parent_folder_id: Some("b".into()),
            },
            WorkspaceFolder {
                id: "b".into(),
                display_name: "B".into(),
                workspace_id: "ws".into(),
                parent_folder_id: Some("a".into()),
            },
        ];
        assert!(folder_path("a", &cyclic).is_some());
    }

    #[test]
    fn parses_capacities_git_and_shortcuts() {
        let caps = parse_capacities_page(
            r#"{"value":[{"id":"c1","displayName":"Prod F64","sku":"F64","region":"East US","state":"Active"}]}"#,
        )
        .unwrap();
        assert_eq!(caps.items.len(), 1);
        assert_eq!(caps.items[0].sku, "F64");

        let conn = parse_git_connection(
            r#"{"gitConnectionState":"ConnectedAndInitialized","gitProviderDetails":{"gitProviderType":"GitHub","repositoryName":"analytics","branchName":"main","directoryName":"fabric"}}"#,
            "ws1",
        )
        .unwrap();
        assert!(conn.is_connected());
        assert_eq!(conn.summary(), "analytics (main, fabric)");

        let status = parse_git_status(
            r#"{"workspaceHead":"abc","remoteCommitHash":"def","changes":[{"itemMetadata":{"itemType":"Notebook","displayName":"ETL","itemIdentifier":{"objectId":"n1"}},"workspaceChange":"Modified","conflictType":"None"}]}"#,
        )
        .unwrap();
        assert_eq!(status.changes.len(), 1);
        assert_eq!(status.changes[0].display_name, "ETL");

        let sc = parse_shortcuts_page(
            r#"{"value":[{"name":"raw_orders","path":"Tables","target":{"type":"OneLake","oneLake":{"workspaceId":"ws2","itemId":"lh2","path":"Tables/orders"}}}]}"#,
        )
        .unwrap();
        assert_eq!(sc.items.len(), 1);
        assert_eq!(
            sc.items[0].target_summary,
            "onelake://ws2/lh2/Tables/orders"
        );
    }

    #[tokio::test]
    async fn lists_and_previews_onelake_files_and_rejects_traversal() {
        let mut store = MemoryLogStore::new();
        store.put("Files/raw/orders.csv", b"id,amt\n1,42\n".to_vec(), None);
        store.put("Files/readme.txt", b"hello".to_vec(), None);

        let root = list_onelake_files(&store, "").await.unwrap();
        assert_eq!(root.entries.len(), 2);
        assert!(root.entries[0].is_dir);
        assert_eq!(root.entries[0].file_name(), "raw");
        assert_eq!(root.entries[1].file_name(), "readme.txt");

        let preview = read_onelake_file_preview(&store, "raw/orders.csv", 6)
            .await
            .unwrap();
        assert_eq!(preview, b"id,amt");

        assert!(normalize_files_path("../Tables/orders").is_err());
        assert!(normalize_files_path("raw\\orders.csv").is_err());
    }
}
