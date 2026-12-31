//! Workspace and Git: what changed on each side, and the two ways to sync.
//!
//! Status comes from Get Status, a commit from Commit To Git and an update
//! from Update From Git (<https://learn.microsoft.com/en-us/rest/api/fabric/core/git>).
//! Both changes read the status again right before they are sent and stop
//! when it is not the one the user reviewed.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use super::{SendError, not_sent};
use crate::model::ItemType;
use crate::plane::Plane;
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Method, Sleeper, encode_path_segment, json_str,
    non_empty,
};
use crate::write_plan::{ConfirmedWrite, WritePlan, WriteRisk};

/// Commit To Git accepts at most this many characters.
pub const MAX_COMMENT_CHARS: usize = 300;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Added,
    Deleted,
    Modified,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Conflict {
    None,
    /// Both sides changed in different ways.
    Conflict,
    /// Both sides made the same change.
    SameChanges,
    Other(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileChange {
    pub path: String,
    pub workspace: Option<ChangeKind>,
    pub remote: Option<ChangeKind>,
    pub conflict: Conflict,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemChange {
    pub object_id: Option<String>,
    pub logical_id: Option<String>,
    pub name: String,
    pub item_type: ItemType,
    pub workspace: Option<ChangeKind>,
    pub remote: Option<ChangeKind>,
    pub conflict: Conflict,
    pub files: Vec<FileChange>,
}

/// What an item's Git badge says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Badge {
    Workspace,
    Incoming,
    Conflict,
    /// Changed the same way on both sides; nothing to decide.
    SameOnBothSides,
}

impl Badge {
    pub fn api_name(self) -> &'static str {
        match self {
            Self::Workspace => "workspace_change",
            Self::Incoming => "incoming_change",
            Self::Conflict => "conflict",
            Self::SameOnBothSides => "same_on_both_sides",
        }
    }
}

impl ItemChange {
    /// Stable identity within one status: the logical id, else the object id.
    pub fn key(&self) -> String {
        self.logical_id
            .as_deref()
            .or(self.object_id.as_deref())
            .unwrap_or_default()
            .to_ascii_lowercase()
    }

    pub fn badge(&self) -> Badge {
        match (&self.conflict, &self.workspace, &self.remote) {
            (Conflict::SameChanges, _, _) => Badge::SameOnBothSides,
            (Conflict::Conflict | Conflict::Other(_), _, _) => Badge::Conflict,
            (Conflict::None, Some(_), Some(_)) => Badge::Conflict,
            (Conflict::None, None, Some(_)) => Badge::Incoming,
            (Conflict::None, _, None) => Badge::Workspace,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SyncStatus {
    /// The commit the workspace is synced to; empty before the first sync.
    pub workspace_head: Option<String>,
    /// The newest commit of the connected branch.
    pub remote_head: Option<String>,
    pub changes: Vec<ItemChange>,
}

impl SyncStatus {
    pub fn with_badge(&self, badge: Badge) -> impl Iterator<Item = &ItemChange> {
        self.changes.iter().filter(move |c| c.badge() == badge)
    }

    /// Changes in Git the workspace does not have.
    pub fn incoming(&self) -> impl Iterator<Item = &ItemChange> {
        self.changes.iter().filter(|c| c.remote.is_some())
    }
}

fn change_kind(v: &Value, key: &str) -> Option<ChangeKind> {
    let raw = non_empty(json_str(v, key))?;
    Some(match raw.as_str() {
        "Added" => ChangeKind::Added,
        "Deleted" => ChangeKind::Deleted,
        "Modified" => ChangeKind::Modified,
        "None" => return None,
        _ => ChangeKind::Other(raw),
    })
}

fn conflict(v: &Value) -> Conflict {
    match non_empty(json_str(v, "conflictType")) {
        None => Conflict::None,
        Some(raw) => match raw.as_str() {
            "None" => Conflict::None,
            "Conflict" => Conflict::Conflict,
            "SameChanges" => Conflict::SameChanges,
            _ => Conflict::Other(raw),
        },
    }
}

/// The body of Get Status.
pub fn parse_sync_status(body: &str) -> Result<SyncStatus, ApiError> {
    let root: Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("Git status is not JSON: {e}")))?;
    let changes = root
        .get("changes")
        .and_then(Value::as_array)
        .ok_or_else(|| ApiError::InvalidResponse("Git status has no `changes`".into()))?;
    let mut changes = changes
        .iter()
        .map(|c| {
            let meta = c.get("itemMetadata").unwrap_or(&Value::Null);
            let id = meta.get("itemIdentifier").unwrap_or(&Value::Null);
            let change = ItemChange {
                object_id: non_empty(json_str(id, "objectId")),
                logical_id: non_empty(json_str(id, "logicalId")),
                name: json_str(meta, "displayName").unwrap_or_default(),
                item_type: ItemType::from_api(&json_str(meta, "itemType").unwrap_or_default()),
                workspace: change_kind(c, "workspaceChange"),
                remote: change_kind(c, "remoteChange"),
                conflict: conflict(c),
                files: c
                    .get("fileChanges")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|f| {
                        Some(FileChange {
                            path: non_empty(json_str(f, "path"))?,
                            workspace: change_kind(f, "workspaceChange"),
                            remote: change_kind(f, "remoteChange"),
                            conflict: conflict(f),
                        })
                    })
                    .collect(),
            };
            if change.key().is_empty() {
                return Err(ApiError::InvalidResponse(
                    "a Git change names no item".into(),
                ));
            }
            Ok(change)
        })
        .collect::<Result<Vec<_>, _>>()?;
    // Two reads are compared, so the order Fabric lists them in must not
    // matter.
    changes.sort_by_key(ItemChange::key);
    for change in &mut changes {
        change.files.sort_by(|a, b| a.path.cmp(&b.path));
    }
    Ok(SyncStatus {
        workspace_head: non_empty(json_str(&root, "workspaceHead")),
        remote_head: non_empty(json_str(&root, "remoteCommitHash")),
        changes,
    })
}

/// What to commit of one item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FileSelection {
    WholeItem,
    /// Only these paths, as the status lists them.
    Files(BTreeSet<String>),
}

/// Items picked for a commit, by [`ItemChange::key`].
pub type Selection = BTreeMap<String, FileSelection>;

/// Why a commit or update cannot be planned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GitRefusal {
    NothingSelected,
    /// The item is no longer in the status, or has nothing to commit.
    NotCommittable(String),
    /// These items changed on both sides.
    Conflicts(Vec<String>),
    /// Git has changes the workspace lacks; Fabric commits only after the
    /// workspace was updated.
    UpdateFirst(usize),
    CommentTooLong(usize),
    NothingIncoming,
    /// Fabric sent no commit id to check against.
    NoHead,
}

fn git_url(workspace_id: &str, action: &str) -> String {
    format!(
        "{}/workspaces/{}/git/{action}",
        Plane::Fabric.base_url(),
        encode_path_segment(workspace_id)
    )
}

/// A commit of exactly `selection`. Never asks Fabric to commit everything.
pub fn plan_commit(
    workspace_id: &str,
    workspace_name: &str,
    status: &SyncStatus,
    selection: &Selection,
    comment: &str,
) -> Result<WritePlan, GitRefusal> {
    if selection.is_empty() {
        return Err(GitRefusal::NothingSelected);
    }
    let comment = comment.trim();
    let length = comment.chars().count();
    if length > MAX_COMMENT_CHARS {
        return Err(GitRefusal::CommentTooLong(length));
    }
    let head = status.workspace_head.as_ref().ok_or(GitRefusal::NoHead)?;
    let conflicts: Vec<String> = status
        .with_badge(Badge::Conflict)
        .map(|c| c.name.clone())
        .collect();
    if !conflicts.is_empty() {
        return Err(GitRefusal::Conflicts(conflicts));
    }
    let incoming = status.with_badge(Badge::Incoming).count();
    if incoming > 0 {
        return Err(GitRefusal::UpdateFirst(incoming));
    }

    let by_file = selection
        .values()
        .any(|s| matches!(s, FileSelection::Files(_)));
    let mut items = Vec::with_capacity(selection.len());
    for (key, files) in selection {
        let change = status
            .changes
            .iter()
            .find(|c| &c.key() == key)
            .ok_or_else(|| GitRefusal::NotCommittable(key.clone()))?;
        if change.badge() != Badge::Workspace {
            return Err(GitRefusal::NotCommittable(change.name.clone()));
        }
        let mut entry = serde_json::Map::new();
        if let Some(id) = &change.logical_id {
            entry.insert("logicalId".into(), json!(id));
        }
        // An item deleted from the workspace has no object id any more.
        if let Some(id) = &change.object_id
            && change.workspace != Some(ChangeKind::Deleted)
        {
            entry.insert("objectId".into(), json!(id));
        }
        if entry.is_empty() {
            return Err(GitRefusal::NotCommittable(change.name.clone()));
        }
        if let FileSelection::Files(paths) = files {
            // An empty list would mean every file.
            let known = paths.iter().all(|p| {
                change
                    .files
                    .iter()
                    .any(|f| &f.path == p && f.workspace.is_some())
            });
            if paths.is_empty() || !known {
                return Err(GitRefusal::NotCommittable(change.name.clone()));
            }
            entry.insert("selectedFiles".into(), json!(paths));
        }
        items.push(Value::Object(entry));
    }

    let mut body = json!({
        "mode": if by_file { "FileLevelSelective" } else { "Selective" },
        "workspaceHead": head,
    });
    body[if by_file {
        "itemsWithFileSelection"
    } else {
        "items"
    }] = Value::Array(items);
    if !comment.is_empty() {
        body["comment"] = json!(comment);
    }
    Ok(WritePlan {
        operation: "devops.git.commit",
        plane: Plane::Fabric,
        method: Method::Post,
        url: git_url(workspace_id, "commitToGit"),
        body: Some(body.to_string()),
        target: workspace_name.to_string(),
        risk: WriteRisk::Medium,
    })
}

/// Which side wins for items changed on both.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictPolicy {
    PreferGit,
    PreferWorkspace,
}

/// What an update from Git does to the workspace, for the confirmation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateEffects {
    pub added: Vec<String>,
    pub overwritten: Vec<String>,
    pub deleted: Vec<String>,
    /// Changed on both sides; what happens depends on the policy. One that
    /// Git wins and that Git deleted is in `deleted` as well.
    pub conflicts: Vec<String>,
    /// Changed or deleted items that hold tables. Git restores definitions,
    /// not data.
    pub data_items: Vec<String>,
}

/// Item types whose tables an update could change or remove.
fn holds_data(item_type: &ItemType) -> bool {
    if let ItemType::Other(name) = item_type {
        return matches!(
            name.as_str(),
            "Datamart"
                | "MirroredWarehouse"
                | "MirroredCatalog"
                | "MirroredAzureDatabricksCatalog"
                | "CosmosDBDatabase"
                | "PostgreSQLDatabase"
                | "SnowflakeDatabase"
        );
    }
    matches!(
        item_type,
        ItemType::Warehouse
            | ItemType::Lakehouse
            | ItemType::SqlDatabase
            | ItemType::SqlEndpoint
            | ItemType::MirroredDatabase
            | ItemType::Eventhouse
            | ItemType::KqlDatabase
            | ItemType::SemanticModel
    )
}

pub fn update_effects(status: &SyncStatus, policy: Option<ConflictPolicy>) -> UpdateEffects {
    let mut out = UpdateEffects::default();
    for change in status.incoming() {
        let name = change.name.clone();
        if holds_data(&change.item_type) && change.remote != Some(ChangeKind::Added) {
            out.data_items.push(name.clone());
        }
        match (change.badge(), &change.remote) {
            (Badge::Conflict, remote) => {
                if policy == Some(ConflictPolicy::PreferGit) && remote == &Some(ChangeKind::Deleted)
                {
                    out.deleted.push(name.clone());
                }
                out.conflicts.push(name);
            }
            (Badge::SameOnBothSides, _) => {}
            (_, Some(ChangeKind::Added)) => out.added.push(name),
            (_, Some(ChangeKind::Deleted)) => out.deleted.push(name),
            _ => out.overwritten.push(name),
        }
    }
    out
}

/// An update of the whole workspace to the newest commit; Fabric cannot
/// update single items.
pub fn plan_update(
    workspace_id: &str,
    workspace_name: &str,
    status: &SyncStatus,
    policy: Option<ConflictPolicy>,
) -> Result<WritePlan, GitRefusal> {
    let (Some(workspace_head), Some(remote_head)) = (&status.workspace_head, &status.remote_head)
    else {
        return Err(GitRefusal::NoHead);
    };
    if status.incoming().next().is_none() {
        return Err(GitRefusal::NothingIncoming);
    }
    let conflicts: Vec<String> = status
        .with_badge(Badge::Conflict)
        .map(|c| c.name.clone())
        .collect();
    let mut body = json!({
        "workspaceHead": workspace_head,
        "remoteCommitHash": remote_head,
        "options": { "allowOverrideItems": true },
    });
    if !conflicts.is_empty() {
        let Some(policy) = policy else {
            return Err(GitRefusal::Conflicts(conflicts));
        };
        body["conflictResolution"] = json!({
            "conflictResolutionType": "Workspace",
            "conflictResolutionPolicy": match policy {
                ConflictPolicy::PreferGit => "PreferRemote",
                ConflictPolicy::PreferWorkspace => "PreferWorkspace",
            },
        });
    }
    Ok(WritePlan {
        operation: "devops.git.update",
        plane: Plane::Fabric,
        method: Method::Post,
        url: git_url(workspace_id, "updateFromGit"),
        body: Some(body.to_string()),
        target: workspace_name.to_string(),
        risk: WriteRisk::High,
    })
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    /// The workspace's Git status with changed files. Fabric may answer
    /// straight away or with an operation to wait for.
    pub async fn git_sync_status(&self, workspace_id: &str) -> Result<SyncStatus, ApiError> {
        let url = format!(
            "{}/workspaces/{}/git/status?includeFilesDetails=true",
            self.base(),
            encode_path_segment(workspace_id)
        );
        let reply = self.retry_throttled(|| self.get_ok(&url)).await?;
        let body = self
            .finish_operation(reply, true)
            .await?
            .ok_or_else(|| ApiError::InvalidResponse("the Git status is empty".into()))?;
        parse_sync_status(&body)
    }

    /// Sends a commit or update planned from `reviewed`, if the workspace
    /// and the branch still show the same changes. The status has no hash of
    /// the content, so an item edited again after the review still matches.
    pub async fn send_git_write(
        &self,
        write: ConfirmedWrite,
        workspace_id: &str,
        reviewed: &SyncStatus,
    ) -> Result<(), SendError> {
        let now = self.git_sync_status(workspace_id).await.map_err(not_sent)?;
        if &now != reviewed {
            return Err(SendError::ChangedSinceReview);
        }
        self.send_write(write).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{FakeTransport, NoSleep, reply, reply_h, run};
    use crate::write_plan::Confirmation;

    const STATUS: &str = r#"{
      "workspaceHead": "aaa", "remoteCommitHash": "bbb",
      "changes": [
        {"itemMetadata":{"itemIdentifier":{"objectId":"O1","logicalId":"L1"},"itemType":"Notebook","displayName":"Clean"},
         "workspaceChange":"Modified","conflictType":"None",
         "fileChanges":[{"path":"notebook-content.py","workspaceChange":"Modified","conflictType":"None"},
                        {"path":".platform","workspaceChange":"Modified","conflictType":"None"}]},
        {"itemMetadata":{"itemIdentifier":{"objectId":"O2","logicalId":"L2"},"itemType":"DataPipeline","displayName":"Old load"},
         "workspaceChange":"Deleted","conflictType":"None"}
      ]}"#;

    fn status() -> SyncStatus {
        parse_sync_status(STATUS).unwrap()
    }

    fn body(plan: &WritePlan) -> Value {
        serde_json::from_str(plan.body.as_deref().unwrap()).unwrap()
    }

    fn whole(keys: &[&str]) -> Selection {
        keys.iter()
            .map(|k| (k.to_string(), FileSelection::WholeItem))
            .collect()
    }

    fn incoming(name: &str, kind: ItemType, conflict: Conflict) -> ItemChange {
        ItemChange {
            object_id: None,
            logical_id: Some(name.to_string()),
            name: name.to_string(),
            item_type: kind,
            workspace: (conflict != Conflict::None).then_some(ChangeKind::Modified),
            remote: Some(ChangeKind::Modified),
            conflict,
            files: Vec::new(),
        }
    }

    #[test]
    fn a_failed_status_read_is_not_a_sent_commit() {
        let t = FakeTransport::always(reply(502, ""));
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let write = plan_commit("ws", "Sales", &status(), &whole(&["l2"]), "")
            .unwrap()
            .confirm(&Confirmation::Accepted)
            .unwrap();
        let Err(SendError::Api(error)) = run(client.send_git_write(write, "ws", &status())) else {
            panic!("the read failed")
        };
        assert!(!crate::devops::may_have_been_applied(&error), "{error:?}");
        assert!(t.requests().iter().all(|r| r.method == Method::Get));
    }

    #[test]
    fn every_kind_of_item_with_tables_is_named_before_an_update() {
        for kind in ["CosmosDBDatabase", "Datamart", "SQLEndpoint", "Warehouse"] {
            let status = SyncStatus {
                changes: vec![incoming("Orders", ItemType::from_api(kind), Conflict::None)],
                ..Default::default()
            };
            assert_eq!(
                update_effects(&status, None).data_items,
                ["Orders"],
                "{kind}"
            );
        }
    }

    #[test]
    fn a_commit_names_exactly_the_selected_items() {
        let plan = plan_commit("ws", "Sales", &status(), &whole(&["l2"]), " done ").unwrap();
        let body = body(&plan);
        assert_eq!(body["mode"], "Selective");
        assert_eq!(body["workspaceHead"], "aaa");
        assert_eq!(body["comment"], "done");
        // A deleted item is named by its logical id only.
        assert_eq!(body["items"], json!([{ "logicalId": "L2" }]));
    }

    #[test]
    fn a_commit_can_stage_single_files() {
        let mut selection = whole(&["l2"]);
        selection.insert(
            "l1".into(),
            FileSelection::Files(["notebook-content.py".to_string()].into()),
        );
        let body = body(&plan_commit("ws", "Sales", &status(), &selection, "").unwrap());
        assert_eq!(body["mode"], "FileLevelSelective");
        assert!(body.get("items").is_none());
        assert_eq!(
            body["itemsWithFileSelection"],
            json!([
                { "logicalId": "L1", "objectId": "O1", "selectedFiles": ["notebook-content.py"] },
                { "logicalId": "L2" }
            ])
        );
    }

    #[test]
    fn an_empty_or_unknown_selection_is_never_widened() {
        let plan = |s: &Selection| plan_commit("ws", "Sales", &status(), s, "").err();
        assert_eq!(plan(&Selection::new()), Some(GitRefusal::NothingSelected));
        for files in [BTreeSet::new(), BTreeSet::from(["other.py".to_string()])] {
            let s = Selection::from([("l1".to_string(), FileSelection::Files(files))]);
            assert_eq!(plan(&s), Some(GitRefusal::NotCommittable("Clean".into())));
        }
        assert_eq!(
            plan(&whole(&["gone"])),
            Some(GitRefusal::NotCommittable("gone".into()))
        );
    }

    #[test]
    fn a_commit_waits_for_incoming_changes_and_conflicts() {
        let mut s = status();
        s.changes
            .push(incoming("Model", ItemType::SemanticModel, Conflict::None));
        assert_eq!(
            plan_commit("ws", "Sales", &s, &whole(&["l1"]), "").err(),
            Some(GitRefusal::UpdateFirst(1))
        );
        s.changes
            .push(incoming("Load", ItemType::DataPipeline, Conflict::Conflict));
        assert_eq!(
            plan_commit("ws", "Sales", &s, &whole(&["l1"]), "").err(),
            Some(GitRefusal::Conflicts(vec!["Load".into()]))
        );
    }

    #[test]
    fn an_update_sends_both_heads_and_needs_the_name_typed() {
        let mut s = status();
        s.changes
            .push(incoming("DW", ItemType::Warehouse, Conflict::None));
        let plan = plan_update("ws", "Sales", &s, None).unwrap();
        assert!(plan.needs_typed_target());
        let sent = body(&plan);
        assert_eq!(sent["workspaceHead"], "aaa");
        assert_eq!(sent["remoteCommitHash"], "bbb");
        assert!(sent.get("conflictResolution").is_none());
        assert_eq!(update_effects(&s, None).data_items, ["DW"]);

        s.changes
            .push(incoming("Load", ItemType::DataPipeline, Conflict::Conflict));
        assert_eq!(
            plan_update("ws", "Sales", &s, None).err(),
            Some(GitRefusal::Conflicts(vec!["Load".into()]))
        );
        let sent = body(&plan_update("ws", "Sales", &s, Some(ConflictPolicy::PreferGit)).unwrap());
        assert_eq!(
            sent["conflictResolution"]["conflictResolutionPolicy"],
            "PreferRemote"
        );
    }

    #[test]
    fn an_item_git_wins_and_deleted_is_listed_as_deleted() {
        let mut s = status();
        let mut change = incoming("Load", ItemType::DataPipeline, Conflict::Conflict);
        change.remote = Some(ChangeKind::Deleted);
        s.changes.push(change);
        let deleted = |policy| update_effects(&s, Some(policy)).deleted;
        assert_eq!(deleted(ConflictPolicy::PreferGit), ["Load"]);
        assert!(deleted(ConflictPolicy::PreferWorkspace).is_empty());
    }

    #[test]
    fn nothing_is_sent_when_the_status_moved_on() {
        let t = FakeTransport::new(vec![reply(200, &STATUS.replace("aaa", "ccc"))]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        let write = plan_commit("ws", "Sales", &status(), &whole(&["l1"]), "")
            .unwrap()
            .confirm(&Confirmation::Accepted)
            .unwrap();
        assert_eq!(
            run(client.send_git_write(write, "ws", &status())),
            Err(SendError::ChangedSinceReview)
        );
        assert_eq!(t.requests().len(), 1);
    }

    #[test]
    fn a_status_computed_as_an_operation_is_waited_for() {
        let t = FakeTransport::new(vec![
            reply_h(
                202,
                &[(
                    "Location",
                    "https://api.fabric.microsoft.com/v1/operations/op",
                )],
                "",
            ),
            reply(200, r#"{"status":"Succeeded"}"#),
            reply(200, STATUS),
        ]);
        let client = FabricClient::new(&t, &NoSleep, "tok");
        assert_eq!(run(client.git_sync_status("ws")), Ok(status()));
        assert!(t.urls()[0].ends_with("/workspaces/ws/git/status?includeFilesDetails=true"));
        assert!(t.urls()[2].ends_with("/operations/op/result"));
    }
}
