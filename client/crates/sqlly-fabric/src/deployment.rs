//! Fabric deployment pipelines, read only: pipelines, their stages, the
//! items in each stage and the recent deploy operations. Nothing here
//! deploys.
//!
//! Pairing across stages comes only from the fields Fabric documents on a
//! stage item (List Deployment Pipeline Stage Items): `sourceItemId` names
//! the paired item in the previous stage and `targetItemId` the paired item
//! in the next stage. Fabric sends each only when the caller has at least
//! contributor access to that other stage's workspace, so a missing field
//! is "not reported", never "not paired". Stages further apart are paired by
//! following those links stage by stage. When Fabric reported no pairing at
//! all for a stage pair, items are matched by type and name and that match
//! is labeled a guess.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::model::{Environment, EnvironmentLabel, ItemType, LabelSource, Workspace};
use crate::rest::{
    ApiError, FabricClient, FabricTransport, Listing, Page, Sleeper, encode_path_segment, json_str,
    non_empty, parse_page, parse_utc, required_str,
};
use crate::snapshot::{
    DefinitionStatus, PartChange, PartView, Snapshot, SnapshotItem, part_changes_between,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentPipeline {
    pub id: String,
    pub display_name: String,
    pub description: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PipelineStage {
    pub id: String,
    /// Position in the pipeline, from zero.
    pub order: u32,
    pub display_name: String,
    pub description: Option<String>,
    /// The assigned workspace; `None` when no workspace is assigned.
    pub workspace_id: Option<String>,
    /// Sent only when the caller can access the workspace.
    pub workspace_name: Option<String>,
    pub is_public: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageItem {
    pub item_id: String,
    pub display_name: String,
    pub item_type: ItemType,
    /// The paired item in the previous stage. Sent only with contributor
    /// access to that stage's workspace.
    pub source_item_id: Option<String>,
    /// The paired item in the next stage, under the same access rule.
    pub target_item_id: Option<String>,
    pub last_deployment_time: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationStatus {
    NotStarted,
    Running,
    Succeeded,
    Failed,
    /// A status Fabric added after this was written, kept verbatim.
    Other(String),
}

impl OperationStatus {
    fn from_api(raw: &str) -> Self {
        match raw {
            "NotStarted" => Self::NotStarted,
            "Running" => Self::Running,
            "Succeeded" => Self::Succeeded,
            "Failed" => Self::Failed,
            other => Self::Other(other.to_string()),
        }
    }
}

/// Who ran a deployment. Fabric always sends `id` and `type`; the display
/// name and user principal name are optional.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Principal {
    pub id: Option<String>,
    pub kind: Option<String>,
    pub display_name: Option<String>,
    pub user_principal_name: Option<String>,
}

impl Principal {
    /// The best name Fabric gave, falling back to the principal ID.
    pub fn label(&self) -> Option<&str> {
        self.display_name
            .as_deref()
            .or(self.user_principal_name.as_deref())
            .or(self.id.as_deref())
    }
}

/// Item counts Fabric recorded before a deployment. Each count is optional:
/// a missing one is not reported, never zero.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreDeploymentCounts {
    pub new_items: Option<u64>,
    pub different_items: Option<u64>,
    pub unchanged_items: Option<u64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PreDeploymentState {
    New,
    Different,
    NoDifference,
    Other(String),
}

/// One item a deployment moved (an execution plan step).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentStep {
    pub index: u32,
    pub description: String,
    pub status: OperationStatus,
    pub pre_state: Option<PreDeploymentState>,
    pub item_type: Option<ItemType>,
    pub source_item_id: Option<String>,
    pub source_name: Option<String>,
    pub target_item_id: Option<String>,
    pub target_name: Option<String>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeploymentOperation {
    pub id: String,
    pub kind: String,
    pub status: OperationStatus,
    pub last_updated: Option<DateTime<Utc>>,
    pub started: Option<DateTime<Utc>>,
    pub ended: Option<DateTime<Utc>>,
    pub source_stage_id: Option<String>,
    pub target_stage_id: Option<String>,
    pub note: Option<String>,
    pub note_truncated: bool,
    pub performed_by: Option<Principal>,
    pub counts: Option<PreDeploymentCounts>,
    /// Items deployed, from Get Deployment Pipeline Operation; `None` until
    /// read (the list call does not include them).
    pub steps: Option<Vec<DeploymentStep>>,
}

impl DeploymentOperation {
    /// When it happened, for sorting and display: end, else start, else the
    /// last update.
    pub fn when(&self) -> Option<DateTime<Utc>> {
        self.ended.or(self.started).or(self.last_updated)
    }
}

/// `GET /deploymentPipelines` page.
pub fn parse_pipelines_page(body: &str) -> Result<Page<DeploymentPipeline>, ApiError> {
    parse_page(body, |v| {
        Ok(DeploymentPipeline {
            id: required_str(v, "id")?,
            display_name: json_str(v, "displayName").unwrap_or_default(),
            description: non_empty(json_str(v, "description")),
        })
    })
}

fn parse_stage(v: &serde_json::Value) -> Result<PipelineStage, ApiError> {
    Ok(PipelineStage {
        id: required_str(v, "id")?,
        order: v
            .get("order")
            .and_then(|o| o.as_u64())
            .and_then(|o| u32::try_from(o).ok())
            .unwrap_or(0),
        display_name: json_str(v, "displayName").unwrap_or_default(),
        description: non_empty(json_str(v, "description")),
        workspace_id: non_empty(json_str(v, "workspaceId")),
        workspace_name: non_empty(json_str(v, "workspaceName")),
        is_public: v.get("isPublic").and_then(|b| b.as_bool()).unwrap_or(false),
    })
}

/// `GET /deploymentPipelines/{id}/stages` page.
pub fn parse_stages_page(body: &str) -> Result<Page<PipelineStage>, ApiError> {
    parse_page(body, parse_stage)
}

/// `GET /deploymentPipelines/{id}/stages/{stageId}/items` page.
pub fn parse_stage_items_page(body: &str) -> Result<Page<StageItem>, ApiError> {
    parse_page(body, |v| {
        Ok(StageItem {
            item_id: required_str(v, "itemId")?,
            display_name: json_str(v, "itemDisplayName").unwrap_or_default(),
            item_type: ItemType::from_api(&json_str(v, "itemType").unwrap_or_default()),
            source_item_id: non_empty(json_str(v, "sourceItemId")),
            target_item_id: non_empty(json_str(v, "targetItemId")),
            last_deployment_time: parse_utc(v, "lastDeploymentTime"),
        })
    })
}

fn parse_principal(v: &serde_json::Value) -> Principal {
    Principal {
        id: non_empty(json_str(v, "id")),
        kind: non_empty(json_str(v, "type")),
        display_name: non_empty(json_str(v, "displayName")),
        user_principal_name: v
            .pointer("/userDetails/userPrincipalName")
            .and_then(|u| u.as_str())
            .map(str::to_string)
            .filter(|s| !s.is_empty()),
    }
}

fn parse_error_message(v: &serde_json::Value) -> Option<String> {
    let message = non_empty(json_str(v, "message"));
    let code = non_empty(json_str(v, "errorCode"));
    match (code, message) {
        (Some(c), Some(m)) => Some(format!("{c}: {m}")),
        (c, m) => m.or(c),
    }
}

fn parse_operation(v: &serde_json::Value) -> Result<DeploymentOperation, ApiError> {
    let count = |key: &str| {
        v.get("preDeploymentDiffInformation")
            .and_then(|d| d.get(key))
            .and_then(|n| n.as_u64())
    };
    let counts = v
        .get("preDeploymentDiffInformation")
        .filter(|d| d.is_object())
        .map(|_| PreDeploymentCounts {
            new_items: count("newItemsCount"),
            different_items: count("differentItemsCount"),
            unchanged_items: count("noDifferenceItemsCount"),
        });
    let steps = v
        .pointer("/executionPlan/steps")
        .and_then(|s| s.as_array())
        .map(|steps| {
            steps
                .iter()
                .map(|s| {
                    let st = s.get("sourceAndTarget");
                    let field = |key: &str| {
                        st.and_then(|st| st.get(key))
                            .and_then(|x| x.as_str())
                            .map(str::to_string)
                            .filter(|x| !x.is_empty())
                    };
                    DeploymentStep {
                        index: s
                            .get("index")
                            .and_then(|i| i.as_u64())
                            .and_then(|i| u32::try_from(i).ok())
                            .unwrap_or(0),
                        description: json_str(s, "description").unwrap_or_default(),
                        status: OperationStatus::from_api(
                            &json_str(s, "status").unwrap_or_default(),
                        ),
                        pre_state: non_empty(json_str(s, "preDeploymentDiffState")).map(
                            |p| match p.as_str() {
                                "New" => PreDeploymentState::New,
                                "Different" => PreDeploymentState::Different,
                                "NoDifference" => PreDeploymentState::NoDifference,
                                _ => PreDeploymentState::Other(p),
                            },
                        ),
                        item_type: field("itemType").map(|t| ItemType::from_api(&t)),
                        source_item_id: field("sourceItemId"),
                        source_name: field("sourceItemDisplayName"),
                        target_item_id: field("targetItemId"),
                        target_name: field("targetItemDisplayName"),
                        error: s.get("error").and_then(parse_error_message),
                    }
                })
                .collect()
        });
    Ok(DeploymentOperation {
        id: required_str(v, "id")?,
        kind: json_str(v, "type").unwrap_or_default(),
        status: OperationStatus::from_api(&json_str(v, "status").unwrap_or_default()),
        last_updated: parse_utc(v, "lastUpdatedTime"),
        started: parse_utc(v, "executionStartTime"),
        ended: parse_utc(v, "executionEndTime"),
        source_stage_id: non_empty(json_str(v, "sourceStageId")),
        target_stage_id: non_empty(json_str(v, "targetStageId")),
        note: v
            .pointer("/note/content")
            .and_then(|n| n.as_str())
            .map(str::to_string)
            .filter(|n| !n.is_empty()),
        note_truncated: v
            .pointer("/note/isTruncated")
            .and_then(|b| b.as_bool())
            .unwrap_or(false),
        performed_by: v
            .get("performedBy")
            .filter(|p| p.is_object())
            .map(parse_principal),
        counts,
        steps,
    })
}

/// `GET /deploymentPipelines/{id}/operations` page (up to the 20 latest).
pub fn parse_operations_page(body: &str) -> Result<Page<DeploymentOperation>, ApiError> {
    parse_page(body, parse_operation)
}

/// `GET /deploymentPipelines/{id}/operations/{operationId}` body, with the
/// execution plan's steps.
pub fn parse_operation_detail(body: &str) -> Result<DeploymentOperation, ApiError> {
    let v: serde_json::Value = serde_json::from_str(body)
        .map_err(|e| ApiError::InvalidResponse(format!("operation body is not JSON: {e}")))?;
    parse_operation(&v)
}

/// A pipeline with its stages, or why the stages could not be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineSummary {
    pub pipeline: DeploymentPipeline,
    /// Sorted by `order`.
    pub stages: Result<Vec<PipelineStage>, ApiError>,
}

/// The pipelines an account can see, with their stages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeploymentInventory {
    pub pipelines: Vec<PipelineSummary>,
    /// False when a listing stopped at the page budget or a pipeline's stages
    /// failed.
    pub complete: bool,
    pub observed_at: DateTime<Utc>,
}

/// One stage's items as read, or why they could not be.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageItems {
    pub stage_id: String,
    pub items: Result<Listing<StageItem>, ApiError>,
}

/// Everything one pipeline's comparison and history need.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PipelineDetail {
    pub pipeline_id: String,
    pub stage_items: Vec<StageItems>,
    /// Newest first.
    pub operations: Result<Vec<DeploymentOperation>, ApiError>,
}

impl<T: FabricTransport + ?Sized, S: Sleeper + ?Sized> FabricClient<'_, T, S> {
    fn pipeline_url(&self, pipeline_id: &str) -> String {
        format!(
            "{}/deploymentPipelines/{}",
            self.base(),
            encode_path_segment(pipeline_id)
        )
    }

    /// List Deployment Pipelines.
    pub async fn list_deployment_pipelines(&self) -> Result<Listing<DeploymentPipeline>, ApiError> {
        let url = format!("{}/deploymentPipelines", self.base());
        self.list_paged(url, parse_pipelines_page).await
    }

    /// List Deployment Pipeline Stages.
    pub async fn list_pipeline_stages(
        &self,
        pipeline_id: &str,
    ) -> Result<Listing<PipelineStage>, ApiError> {
        let url = format!("{}/stages", self.pipeline_url(pipeline_id));
        self.list_paged(url, parse_stages_page).await
    }

    /// List Deployment Pipeline Stage Items.
    pub async fn list_stage_items(
        &self,
        pipeline_id: &str,
        stage_id: &str,
    ) -> Result<Listing<StageItem>, ApiError> {
        let url = format!(
            "{}/stages/{}/items",
            self.pipeline_url(pipeline_id),
            encode_path_segment(stage_id)
        );
        self.list_paged(url, parse_stage_items_page).await
    }

    /// List Deployment Pipeline Operations (Fabric keeps the 20 latest).
    pub async fn list_pipeline_operations(
        &self,
        pipeline_id: &str,
    ) -> Result<Listing<DeploymentOperation>, ApiError> {
        let url = format!("{}/operations", self.pipeline_url(pipeline_id));
        self.list_paged(url, parse_operations_page).await
    }

    /// Get Deployment Pipeline Operation: one deployment with the items it
    /// moved.
    pub async fn get_pipeline_operation(
        &self,
        pipeline_id: &str,
        operation_id: &str,
    ) -> Result<DeploymentOperation, ApiError> {
        let url = format!(
            "{}/operations/{}",
            self.pipeline_url(pipeline_id),
            encode_path_segment(operation_id)
        );
        let reply = self.get_ok(&url).await?;
        parse_operation_detail(&reply.body)
    }

    /// Pipelines and their stages. A pipeline whose stages fail is kept with
    /// the error; the listing itself failing is an error.
    pub async fn load_deployment_inventory(
        &self,
        now: DateTime<Utc>,
    ) -> Result<DeploymentInventory, ApiError> {
        let listing = self.list_deployment_pipelines().await?;
        let mut complete = listing.complete;
        let mut pipelines = Vec::with_capacity(listing.items.len());
        for pipeline in listing.items {
            let stages = match self.list_pipeline_stages(&pipeline.id).await {
                Ok(l) => {
                    complete &= l.complete;
                    let mut stages = l.items;
                    stages.sort_by_key(|s| s.order);
                    Ok(stages)
                }
                Err(e) => {
                    complete = false;
                    Err(e)
                }
            };
            pipelines.push(PipelineSummary { pipeline, stages });
        }
        Ok(DeploymentInventory {
            pipelines,
            complete,
            observed_at: now,
        })
    }

    /// Every stage's items and the operation list for one pipeline. Stages
    /// without an assigned workspace are skipped. Failures stay per stage.
    pub async fn load_pipeline_detail(
        &self,
        pipeline_id: &str,
        stages: &[PipelineStage],
    ) -> PipelineDetail {
        let mut stage_items = Vec::new();
        for stage in stages.iter().filter(|s| s.workspace_id.is_some()) {
            stage_items.push(StageItems {
                stage_id: stage.id.clone(),
                items: self.list_stage_items(pipeline_id, &stage.id).await,
            });
        }
        let operations = self
            .list_pipeline_operations(pipeline_id)
            .await
            .map(|l| sort_operations(l.items));
        PipelineDetail {
            pipeline_id: pipeline_id.to_string(),
            stage_items,
            operations,
        }
    }
}

/// Newest first; operations with no time last.
pub fn sort_operations(mut ops: Vec<DeploymentOperation>) -> Vec<DeploymentOperation> {
    ops.sort_by(|a, b| b.when().cmp(&a.when()).then_with(|| a.id.cmp(&b.id)));
    ops
}

/// The environment a stage stands for: from its name when it names one
/// ("Development", "Test", "Production"), else from its position (first
/// stage Dev, last Prod, any other Test).
pub fn stage_environment(stage: &PipelineStage, stage_count: usize) -> Environment {
    if let Some(label) = crate::model::environment_from_name(&stage.display_name) {
        return label.environment;
    }
    let last = stage_count.saturating_sub(1) as u32;
    if stage.order == 0 {
        Environment::Dev
    } else if stage.order >= last {
        Environment::Prod
    } else {
        Environment::Test
    }
}

/// A workspace's place in a deployment pipeline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageAssignment {
    pub pipeline_id: String,
    pub pipeline_name: String,
    pub stage_id: String,
    pub stage_name: String,
    pub order: u32,
    pub environment: Environment,
}

/// Workspace id (lowercase) to the stage it is assigned to. A workspace can
/// be assigned to one stage of one pipeline only, so there is no conflict
/// to resolve; if two were reported, the first pipeline listed wins.
pub fn stage_assignments(inv: &DeploymentInventory) -> BTreeMap<String, StageAssignment> {
    let mut out = BTreeMap::new();
    for p in &inv.pipelines {
        let Ok(stages) = &p.stages else { continue };
        for stage in stages {
            let Some(ws) = &stage.workspace_id else {
                continue;
            };
            out.entry(ws.to_ascii_lowercase())
                .or_insert_with(|| StageAssignment {
                    pipeline_id: p.pipeline.id.clone(),
                    pipeline_name: p.pipeline.display_name.clone(),
                    stage_id: stage.id.clone(),
                    stage_name: stage.display_name.clone(),
                    order: stage.order,
                    environment: stage_environment(stage, stages.len()),
                });
        }
    }
    out
}

/// Relabels workspaces assigned to a stage: the stage overrides the name
/// heuristic (and a user label, which only applies outside a pipeline).
pub fn apply_stage_labels(
    workspaces: &mut [Workspace],
    assignments: &BTreeMap<String, StageAssignment>,
) {
    for ws in workspaces {
        if let Some(a) = assignments.get(&ws.id.to_ascii_lowercase()) {
            ws.environment = Some(EnvironmentLabel {
                environment: a.environment,
                source: LabelSource::DeploymentStage,
            });
        }
    }
}

/// How two items in different stages were paired.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PairBasis {
    /// Fabric's `sourceItemId` / `targetItemId`, followed stage by stage.
    DeploymentPipeline,
    /// Fabric reported no pairing; same type and name. A guess.
    NameGuess,
}

/// Item pairs between two stages, source item id to target item id
/// (lowercase), with how each was paired.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StagePairing {
    pub pairs: BTreeMap<String, (String, PairBasis)>,
    /// Two adjacent stages on the way both hold items and Fabric sent no
    /// pairing field for any of them, so name guesses filled in. Fabric
    /// leaves the fields out both when nothing was deployed between the
    /// two stages and when the caller lacks contributor access to one of
    /// the workspaces; the two cannot be told apart, so neither is claimed.
    /// Never set for a stage with no items: there is nothing to pair.
    pub pairing_not_reported: bool,
}

fn adjacent_links(from: &[StageItem], to: &[StageItem]) -> (BTreeMap<String, String>, bool) {
    let from_ids: BTreeSet<String> = from
        .iter()
        .map(|i| i.item_id.to_ascii_lowercase())
        .collect();
    let to_ids: BTreeSet<String> = to.iter().map(|i| i.item_id.to_ascii_lowercase()).collect();
    let mut links = BTreeMap::new();
    let mut reported = false;
    for item in from {
        if let Some(t) = &item.target_item_id {
            reported = true;
            let t = t.to_ascii_lowercase();
            if to_ids.contains(&t) {
                links.insert(item.item_id.to_ascii_lowercase(), t);
            }
        }
    }
    for item in to {
        if let Some(s) = &item.source_item_id {
            reported = true;
            let s = s.to_ascii_lowercase();
            if from_ids.contains(&s) {
                links
                    .entry(s)
                    .or_insert_with(|| item.item_id.to_ascii_lowercase());
            }
        }
    }
    (links, reported)
}

fn name_key(item: &StageItem) -> (String, String) {
    (
        item.item_type.api_name().to_string(),
        item.display_name.to_lowercase(),
    )
}

/// Pairs the items of stage `a` with those of stage `b` (any two stages;
/// `stages` is every stage's item list in pipeline order). Declared links
/// are followed through each stage in between; where a hop reported no
/// pairing at all, that hop pairs by type and name and every pair through
/// it is a guess.
pub fn pair_stages(stages: &[&[StageItem]], a: usize, b: usize) -> StagePairing {
    let mut out = StagePairing::default();
    if a == b || a >= stages.len() || b >= stages.len() {
        return out;
    }
    let (lo, hi) = (a.min(b), a.max(b));
    // Current pairing from stage `lo` to the stage reached so far.
    let mut chain: BTreeMap<String, (String, PairBasis)> = stages[lo]
        .iter()
        .map(|i| {
            let id = i.item_id.to_ascii_lowercase();
            (id.clone(), (id, PairBasis::DeploymentPipeline))
        })
        .collect();
    for hop in lo..hi {
        let (from, to) = (stages[hop], stages[hop + 1]);
        let (mut links, reported) = adjacent_links(from, to);
        let mut basis_of_hop = PairBasis::DeploymentPipeline;
        // An empty stage has nothing to pair: no links there is simply a
        // stage nothing was deployed to, not pairing left unreported.
        if !reported && !from.is_empty() && !to.is_empty() {
            out.pairing_not_reported = true;
            basis_of_hop = PairBasis::NameGuess;
            let mut by_name: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
            for t in to {
                by_name
                    .entry(name_key(t))
                    .or_default()
                    .push(t.item_id.to_ascii_lowercase());
            }
            for f in from {
                if let Some(ids) = by_name.get_mut(&name_key(f))
                    && !ids.is_empty()
                {
                    links.insert(f.item_id.to_ascii_lowercase(), ids.remove(0));
                }
            }
        }
        chain = chain
            .into_iter()
            .filter_map(|(start, (cur, basis))| {
                let next = links.get(&cur)?;
                let basis = if basis == PairBasis::NameGuess || basis_of_hop == PairBasis::NameGuess
                {
                    PairBasis::NameGuess
                } else {
                    PairBasis::DeploymentPipeline
                };
                Some((start, (next.clone(), basis)))
            })
            .collect();
    }
    out.pairs = if a <= b {
        chain
    } else {
        chain
            .into_iter()
            .map(|(lo_id, (hi_id, basis))| (hi_id, (lo_id, basis)))
            .collect()
    };
    out
}

/// Where an item stands between a source and a target stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum StageStatus {
    /// Only in the source stage: never deployed to the target.
    NotDeployed,
    /// Only in the target stage. Deploying never deletes, so an item removed
    /// upstream stays here.
    OnlyInTarget,
    /// In both, definitions differ.
    Different,
    /// In both; a definition could not be read on one side.
    NoAccess,
    /// In both, definitions match.
    Same,
    /// In both; definitions not compared (not read, or no definition API).
    InBoth,
}

pub const STAGE_STATUS_ORDER: [StageStatus; 6] = [
    StageStatus::NotDeployed,
    StageStatus::OnlyInTarget,
    StageStatus::Different,
    StageStatus::NoAccess,
    StageStatus::Same,
    StageStatus::InBoth,
];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageRow {
    pub source: Option<StageItem>,
    pub target: Option<StageItem>,
    pub item_type: ItemType,
    pub status: StageStatus,
    /// `None` for one-sided rows.
    pub basis: Option<PairBasis>,
    /// Changed definition files, when both were read and differ.
    pub parts: Vec<PartChange>,
}

impl StageRow {
    pub fn name(&self) -> &str {
        self.target
            .as_ref()
            .or(self.source.as_ref())
            .map(|i| i.display_name.as_str())
            .unwrap_or("")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StageComparison {
    pub rows: Vec<StageRow>,
    pub pairing_not_reported: bool,
    /// Whether definitions were read and compared for paired rows.
    pub definitions_compared: bool,
}

impl StageComparison {
    pub fn count(&self, status: StageStatus) -> usize {
        self.rows.iter().filter(|r| r.status == status).count()
    }
}

/// Definitions read for each stage, as snapshots of the stage workspaces.
pub struct StageDefinitions<'a> {
    pub source: &'a Snapshot,
    pub target: &'a Snapshot,
}

/// Replaces every occurrence of each `from` id (any case) with its `to` id
/// in `text`, so a definition that names its own stage's items compares
/// equal to the one naming the paired items in the other stage.
///
/// The text is walked as bytes and a candidate is looked at as a 36-byte
/// window, never by slicing the `str`: any text may follow a hex digit,
/// and a window can end inside a multi-byte character. Text with nothing
/// to replace is returned borrowed.
fn map_ids<'t>(text: &'t str, map: &BTreeMap<String, String>) -> Cow<'t, str> {
    const ID_LEN: usize = 36;
    if map.is_empty() {
        return Cow::Borrowed(text);
    }
    let bytes = text.as_bytes();
    let mut out: Option<String> = None;
    // Bytes of `text` before this are already in `out`.
    let mut copied = 0;
    let mut i = 0;
    while i + ID_LEN <= bytes.len() {
        let starts_token = bytes[i].is_ascii_hexdigit()
            && bytes[i + 8] == b'-'
            && bytes[i + 13] == b'-'
            && bytes[i + 18] == b'-'
            && bytes[i + 23] == b'-'
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric());
        let ends_token = !bytes
            .get(i + ID_LEN)
            .is_some_and(|b| b.is_ascii_alphanumeric());
        if starts_token && ends_token {
            let mut window = [0u8; ID_LEN];
            window.copy_from_slice(&bytes[i..i + ID_LEN]);
            window.make_ascii_lowercase();
            // A window that ends inside a character is not UTF-8, so it is
            // no ID; one that is UTF-8 ends on a character boundary.
            if let Some(to) = std::str::from_utf8(&window).ok().and_then(|id| map.get(id)) {
                let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
                out.push_str(&text[copied..i]);
                out.push_str(to);
                i += ID_LEN;
                copied = i;
                continue;
            }
        }
        i += 1;
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[copied..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
}

/// A stage snapshot's items by lowercase item id; the first wins.
fn items_by_id(snapshot: &Snapshot) -> HashMap<String, &SnapshotItem> {
    let mut map = HashMap::with_capacity(snapshot.items.len());
    for item in &snapshot.items {
        map.entry(item.key.item_id.to_ascii_lowercase())
            .or_insert(item);
    }
    map
}

/// Compares stage `source_ix` with `target_ix`. With `definitions`, paired
/// items' definitions are diffed after mapping the source stage's paired
/// item ids and workspace id to the target's (deployment rebinds those, so
/// they are not a difference).
pub fn compare_stages(
    stages: &[&[StageItem]],
    source_ix: usize,
    target_ix: usize,
    definitions: Option<&StageDefinitions<'_>>,
    max_diff_lines: usize,
) -> StageComparison {
    let pairing = pair_stages(stages, source_ix, target_ix);
    let empty: &[StageItem] = &[];
    let source = stages.get(source_ix).copied().unwrap_or(empty);
    let target = stages.get(target_ix).copied().unwrap_or(empty);
    let target_by_id: BTreeMap<String, &StageItem> = target
        .iter()
        .map(|i| (i.item_id.to_ascii_lowercase(), i))
        .collect();

    let mut id_map: BTreeMap<String, String> = pairing
        .pairs
        .iter()
        .map(|(s, (t, _))| (s.clone(), t.clone()))
        .collect();
    if let Some(d) = definitions {
        id_map.insert(
            d.source.workspace_id.to_ascii_lowercase(),
            d.target.workspace_id.to_ascii_lowercase(),
        );
    }

    // Each stage's definitions by item id, built once for every row.
    let definitions_by_id = definitions.map(|d| (items_by_id(d.source), items_by_id(d.target)));

    let mut used = BTreeSet::new();
    let mut rows = Vec::new();
    for s in source {
        let sid = s.item_id.to_ascii_lowercase();
        let paired = pairing
            .pairs
            .get(&sid)
            .and_then(|(tid, basis)| target_by_id.get(tid).map(|t| (*t, *basis)));
        match paired {
            Some((t, basis)) => {
                used.insert(t.item_id.to_ascii_lowercase());
                let (status, parts) = match &definitions_by_id {
                    Some((source_defs, target_defs)) => compare_definitions(
                        source_defs.get(&sid).copied(),
                        target_defs.get(&t.item_id.to_ascii_lowercase()).copied(),
                        &id_map,
                        max_diff_lines,
                    ),
                    None => (StageStatus::InBoth, Vec::new()),
                };
                rows.push(StageRow {
                    source: Some(s.clone()),
                    target: Some(t.clone()),
                    item_type: t.item_type.clone(),
                    status,
                    basis: Some(basis),
                    parts,
                });
            }
            None => rows.push(StageRow {
                source: Some(s.clone()),
                target: None,
                item_type: s.item_type.clone(),
                status: StageStatus::NotDeployed,
                basis: None,
                parts: Vec::new(),
            }),
        }
    }
    for t in target {
        if !used.contains(&t.item_id.to_ascii_lowercase()) {
            rows.push(StageRow {
                source: None,
                target: Some(t.clone()),
                item_type: t.item_type.clone(),
                status: StageStatus::OnlyInTarget,
                basis: None,
                parts: Vec::new(),
            });
        }
    }
    rows.sort_by(|a, b| {
        a.status
            .cmp(&b.status)
            .then_with(|| a.name().to_lowercase().cmp(&b.name().to_lowercase()))
            .then_with(|| a.name().cmp(b.name()))
    });
    StageComparison {
        rows,
        pairing_not_reported: pairing.pairing_not_reported,
        definitions_compared: definitions.is_some(),
    }
}

/// Compares a paired item's two definitions, borrowing both: only a source
/// part that names a mapped ID is rewritten, and nothing else is copied.
fn compare_definitions(
    source: Option<&SnapshotItem>,
    target: Option<&SnapshotItem>,
    id_map: &BTreeMap<String, String>,
    max_diff_lines: usize,
) -> (StageStatus, Vec<PartChange>) {
    let (Some(s), Some(t)) = (source, target) else {
        return (StageStatus::InBoth, Vec::new());
    };
    let blocked = |st: &DefinitionStatus| {
        matches!(
            st,
            DefinitionStatus::Denied(_) | DefinitionStatus::Failed(_)
        )
    };
    if blocked(&s.definition) || blocked(&t.definition) {
        return (StageStatus::NoAccess, Vec::new());
    }
    if s.definition != DefinitionStatus::Captured || t.definition != DefinitionStatus::Captured {
        return (StageStatus::InBoth, Vec::new());
    }
    // Only content is compared: names and descriptions are stage-local,
    // and so is the `.platform` part, which names the item.
    fn content(item: &SnapshotItem) -> impl Iterator<Item = &crate::snapshot::SnapshotPart> {
        item.parts.iter().filter(|p| p.path != ".platform")
    }
    let source_parts: Vec<PartView<'_>> = content(s)
        .map(|p| PartView {
            path: &p.path,
            sha256: &p.sha256,
            text: p.text.as_deref().map(|text| map_ids(text, id_map)),
        })
        .collect();
    let target_parts: Vec<PartView<'_>> = content(t).map(PartView::from).collect();
    let parts = part_changes_between(&source_parts, &target_parts, max_diff_lines);
    if parts.is_empty() {
        (StageStatus::Same, parts)
    } else {
        (StageStatus::Different, parts)
    }
}

/// Declared pairs between two workspaces' items when both workspaces are
/// stages of the same pipeline: before item id to after item id. `None`
/// when they are not in one pipeline, or the items of one of the two
/// stages or of a stage between them were not read. A stage that is not on
/// the way from one to the other plays no part, read or not, and a stage
/// with no workspace assigned has no items.
pub fn workspace_pairs(
    stages: &[PipelineStage],
    stage_items: &[StageItems],
    before_ws: &str,
    after_ws: &str,
) -> Option<BTreeMap<String, String>> {
    let ix = |ws: &str| {
        stages.iter().position(|s| {
            s.workspace_id
                .as_deref()
                .is_some_and(|w| w.eq_ignore_ascii_case(ws))
        })
    };
    let (a, b) = (ix(before_ws)?, ix(after_ws)?);
    let (lo, hi) = (a.min(b), a.max(b));
    let empty: &[StageItem] = &[];
    let lists: Vec<&[StageItem]> = stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let read = stage_items
                .iter()
                .find(|si| si.stage_id == s.id)
                .and_then(|si| si.items.as_ref().ok())
                .map(|l| l.items.as_slice());
            match read {
                Some(items) => Some(items),
                None if i < lo || i > hi || s.workspace_id.is_none() => Some(empty),
                None => None,
            }
        })
        .collect::<Option<Vec<_>>>()?;
    let pairing = pair_stages(&lists, a, b);
    Some(
        pairing
            .pairs
            .into_iter()
            .filter(|(_, (_, basis))| *basis == PairBasis::DeploymentPipeline)
            .map(|(s, (t, _))| (s, t))
            .collect(),
    )
}

/// Copyable Markdown of a stage comparison.
pub fn comparison_markdown(
    pipeline: &DeploymentPipeline,
    source: &PipelineStage,
    target: &PipelineStage,
    cmp: &StageComparison,
) -> String {
    use std::fmt::Write;
    let esc = crate::export::md_cell;
    let mut md = String::new();
    let _ = writeln!(
        md,
        "# Deployment pipeline comparison: {}\n",
        esc(&pipeline.display_name)
    );
    let ws = |s: &PipelineStage| {
        s.workspace_name
            .clone()
            .or_else(|| s.workspace_id.clone())
            .unwrap_or_else(|| "no workspace assigned".to_string())
    };
    let _ = writeln!(
        md,
        "Source stage: {} ({})  \nTarget stage: {} ({})\n",
        esc(&source.display_name),
        esc(&ws(source)),
        esc(&target.display_name),
        esc(&ws(target))
    );
    let counts = STAGE_STATUS_ORDER
        .iter()
        .map(|s| format!("{} {}", status_label(*s), cmp.count(*s)))
        .collect::<Vec<_>>()
        .join(", ");
    let _ = writeln!(md, "{counts}\n");
    if cmp.pairing_not_reported {
        let _ = writeln!(
            md,
            "> Fabric reported no item pairing between at least two stages on the way: either nothing was deployed between them yet, or this account lacks contributor access to both workspaces. Those items are matched by type and name, which is a guess.\n"
        );
    }
    if !cmp.definitions_compared {
        let _ = writeln!(
            md,
            "> Definitions were not compared; items in both stages are listed as In both.\n"
        );
    } else {
        let _ = writeln!(
            md,
            "> Definitions were compared after mapping paired item IDs and the stage workspace ID, which deployment rebinds.\n"
        );
    }
    let _ = writeln!(
        md,
        "| Status | Item | Type | Source ID | Target ID | Paired by |"
    );
    let _ = writeln!(md, "|---|---|---|---|---|---|");
    for r in &cmp.rows {
        let id = |i: &Option<StageItem>| {
            i.as_ref()
                .map(|i| format!("`{}`", i.item_id))
                .unwrap_or_default()
        };
        let basis = match r.basis {
            Some(PairBasis::DeploymentPipeline) => "Deployment pipeline",
            Some(PairBasis::NameGuess) => "Name (guess)",
            None => "",
        };
        let _ = writeln!(
            md,
            "| {} | {} | {} | {} | {} | {} |",
            status_label(r.status),
            esc(r.name()),
            r.item_type.api_name(),
            id(&r.source),
            id(&r.target),
            basis
        );
    }
    let changed: Vec<&StageRow> = cmp.rows.iter().filter(|r| !r.parts.is_empty()).collect();
    if !changed.is_empty() {
        md.push('\n');
        for r in changed {
            let _ = writeln!(md, "## {} ({})\n", esc(r.name()), r.item_type.api_name());
            for p in &r.parts {
                let kind = match p.kind {
                    crate::snapshot::PartChangeKind::Added => "only in target",
                    crate::snapshot::PartChangeKind::Removed => "only in source",
                    crate::snapshot::PartChangeKind::Modified => "differs",
                };
                let _ = writeln!(md, "- `{}`: {kind}", p.path);
            }
            md.push('\n');
        }
    }
    md
}

fn status_label(s: StageStatus) -> &'static str {
    match s {
        StageStatus::NotDeployed => "Not deployed",
        StageStatus::OnlyInTarget => "Only in target",
        StageStatus::Different => "Different",
        StageStatus::NoAccess => "No access",
        StageStatus::Same => "Same",
        StageStatus::InBoth => "In both",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{FactSource, ResourceKey};
    use crate::snapshot::{SnapshotPart, build_snapshot};

    fn si(id: &str, name: &str, ty: &str, src: Option<&str>, tgt: Option<&str>) -> StageItem {
        StageItem {
            item_id: id.into(),
            display_name: name.into(),
            item_type: ItemType::from_api(ty),
            source_item_id: src.map(Into::into),
            target_item_id: tgt.map(Into::into),
            last_deployment_time: None,
        }
    }

    fn guid(n: u32) -> String {
        format!("00000000-0000-4000-8000-{n:012}")
    }

    #[test]
    fn parses_the_documented_stage_items_sample() {
        let body = r#"{"value":[
          {"itemId":"a7654a17-c5d1-4539-b9ec-022075545e50","itemDisplayName":"Sales datamart","itemType":"Datamart","sourceItemId":"6bfe235c-6d7b-41b7-98a6-2b8276b3e82b","lastDeploymentTime":"2021-06-06T11:55:59.057Z"},
          {"itemId":"9046e4cc-8aea-4a7a-a3b5-1a78b1447d82","itemDisplayName":"Sales dashboard","itemType":"Dashboard"}
        ],"continuationToken":"LDEsMTAwMDAwLDA%3D"}"#;
        let page = parse_stage_items_page(body).unwrap();
        assert_eq!(page.items.len(), 2);
        assert_eq!(
            page.items[0].source_item_id.as_deref(),
            Some("6bfe235c-6d7b-41b7-98a6-2b8276b3e82b")
        );
        assert!(page.items[0].last_deployment_time.is_some());
        assert_eq!(page.items[1].source_item_id, None);
        assert_eq!(page.items[1].item_type, ItemType::Other("Dashboard".into()));
        assert_eq!(
            page.continuation_token.as_deref(),
            Some("LDEsMTAwMDAwLDA%3D")
        );
    }

    #[test]
    fn parses_stages_with_and_without_a_workspace() {
        let body = r#"{"value":[
          {"id":"s0","order":0,"displayName":"Development","workspaceId":"w0","workspaceName":"WS Dev","isPublic":false},
          {"id":"s2","order":2,"displayName":"Production","isPublic":true}
        ]}"#;
        let page = parse_stages_page(body).unwrap();
        assert_eq!(page.items[0].workspace_name.as_deref(), Some("WS Dev"));
        assert_eq!(page.items[1].workspace_id, None);
        assert!(page.items[1].is_public);
    }

    #[test]
    fn operation_detail_lists_deployed_items_and_keeps_missing_counts_unknown() {
        let body = r#"{
          "id":"op1","type":"Deploy","status":"Succeeded",
          "lastUpdatedTime":"2020-12-13T09:26:43.153",
          "executionStartTime":"2020-12-13T09:25:43.153Z",
          "executionEndTime":"2020-12-13T09:26:43.153Z",
          "sourceStageId":"s0","targetStageId":"s1",
          "executionPlan":{"steps":[
            {"index":0,"description":"ReportDeployment","status":"Succeeded","preDeploymentDiffState":"Different",
             "sourceAndTarget":{"sourceItemId":"a","sourceItemDisplayName":"Source report","targetItemId":"b","targetItemDisplayName":"Target report","itemType":"Report"}},
            {"index":1,"description":"DataflowDeployment","status":"Failed","preDeploymentDiffState":"New",
             "sourceAndTarget":{"sourceItemId":"c","sourceItemDisplayName":"Flow"},
             "error":{"errorCode":"Boom","message":"It failed"}}
          ]},
          "note":{"content":"Sample note","isTruncated":true},
          "preDeploymentDiffInformation":{"newItemsCount":3},
          "performedBy":{"id":"u1","type":"User","displayName":"Dana","userDetails":{"userPrincipalName":"dana@example.com"}}
        }"#;
        let op = parse_operation_detail(body).unwrap();
        let steps = op.steps.as_ref().unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].pre_state, Some(PreDeploymentState::Different));
        assert_eq!(steps[0].target_item_id.as_deref(), Some("b"));
        assert_eq!(steps[1].target_item_id, None);
        assert_eq!(steps[1].error.as_deref(), Some("Boom: It failed"));
        let counts = op.counts.unwrap();
        assert_eq!(counts.new_items, Some(3));
        assert_eq!(counts.different_items, None, "missing is unknown, not 0");
        assert!(op.note_truncated);
        assert_eq!(op.performed_by.unwrap().label(), Some("Dana"));
        assert!(op.last_updated.is_some(), "zone-less time is read as UTC");
    }

    #[test]
    fn list_operations_have_no_steps_until_read() {
        let body = r#"{"value":[{"id":"op1","type":"Deploy","status":"Running"}]}"#;
        let page = parse_operations_page(body).unwrap();
        assert_eq!(page.items[0].steps, None);
        assert_eq!(page.items[0].status, OperationStatus::Running);
        assert_eq!(page.items[0].performed_by, None);
    }

    fn three_stages() -> (Vec<StageItem>, Vec<StageItem>, Vec<StageItem>) {
        let (d1, d2, d3) = (guid(1), guid(2), guid(3));
        let (t1, t2) = (guid(11), guid(12));
        let (p1, p9) = (guid(21), guid(29));
        let dev = vec![
            si(&d1, "GoldLoad", "DataPipeline", None, Some(&t1)),
            si(&d2, "Sales", "SemanticModel", None, Some(&t2)),
            si(&d3, "Scratch", "Notebook", None, None),
        ];
        let test = vec![
            si(&t1, "GoldLoad", "DataPipeline", Some(&d1), Some(&p1)),
            si(&t2, "Sales", "SemanticModel", Some(&d2), None),
        ];
        let prod = vec![
            si(&p1, "GoldLoad", "DataPipeline", Some(&t1), None),
            si(&p9, "Legacy", "Report", None, None),
        ];
        (dev, test, prod)
    }

    #[test]
    fn non_adjacent_stages_pair_through_the_stage_between() {
        let (dev, test, prod) = three_stages();
        let stages: Vec<&[StageItem]> = vec![&dev, &test, &prod];
        let p = pair_stages(&stages, 0, 2);
        assert!(!p.pairing_not_reported);
        assert_eq!(p.pairs.len(), 1);
        assert_eq!(
            p.pairs.get(&guid(1)),
            Some(&(guid(21), PairBasis::DeploymentPipeline))
        );
        // Reversed direction maps target to source.
        let back = pair_stages(&stages, 2, 0);
        assert_eq!(
            back.pairs.get(&guid(21)).map(|p| p.0.clone()),
            Some(guid(1))
        );
    }

    #[test]
    fn comparison_lists_undeployed_orphans_and_items_in_both() {
        let (dev, test, prod) = three_stages();
        let stages: Vec<&[StageItem]> = vec![&dev, &test, &prod];
        let cmp = compare_stages(&stages, 0, 2, None, 100);
        assert_eq!(cmp.count(StageStatus::NotDeployed), 2, "Sales and Scratch");
        assert_eq!(cmp.count(StageStatus::OnlyInTarget), 1, "Legacy");
        assert_eq!(cmp.count(StageStatus::InBoth), 1, "GoldLoad");
        assert!(!cmp.definitions_compared);
        assert_eq!(cmp.rows[0].status, StageStatus::NotDeployed);
    }

    #[test]
    fn a_hop_without_pairing_fields_falls_back_to_a_labeled_name_guess() {
        let dev = vec![si(&guid(1), "GoldLoad", "DataPipeline", None, None)];
        let test = vec![
            si(&guid(11), "goldload", "DataPipeline", None, None),
            si(&guid(12), "GoldLoad", "Notebook", None, None),
        ];
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let p = pair_stages(&stages, 0, 1);
        assert!(p.pairing_not_reported);
        assert_eq!(
            p.pairs.get(&guid(1)),
            Some(&(guid(11), PairBasis::NameGuess)),
            "type must match too"
        );
    }

    #[test]
    fn declared_pairing_wins_over_a_same_name_item() {
        // Dev "Sales" was deployed as Test "Sales v2"; Test also has an
        // unrelated "Sales".
        let dev = vec![si(&guid(1), "Sales", "Report", None, Some(&guid(11)))];
        let test = vec![
            si(&guid(11), "Sales v2", "Report", Some(&guid(1)), None),
            si(&guid(12), "Sales", "Report", None, None),
        ];
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let cmp = compare_stages(&stages, 0, 1, None, 100);
        let both = cmp
            .rows
            .iter()
            .find(|r| r.status == StageStatus::InBoth)
            .unwrap();
        assert_eq!(both.target.as_ref().unwrap().item_id, guid(11));
        assert_eq!(cmp.count(StageStatus::OnlyInTarget), 1);
    }

    fn snap(ws: &str, items: Vec<(&str, &str, Option<&str>)>) -> Snapshot {
        let items = items
            .into_iter()
            .map(|(id, name, text)| SnapshotItem {
                key: ResourceKey {
                    workspace_id: ws.into(),
                    item_id: id.into(),
                },
                item_type: ItemType::DataPipeline,
                display_name: name.into(),
                description: None,
                definition: if text.is_some() {
                    DefinitionStatus::Captured
                } else {
                    DefinitionStatus::Denied("403".into())
                },
                parts: text
                    .map(|t| {
                        vec![SnapshotPart {
                            path: "pipeline-content.json".into(),
                            sha256: format!("{:x}", t.len()),
                            size: t.len(),
                            text: Some(t.into()),
                        }]
                    })
                    .unwrap_or_default(),
            })
            .collect();
        build_snapshot(
            "s",
            chrono::Utc::now(),
            ws,
            ws,
            items,
            true,
            Vec::new(),
            FactSource::SampleData,
        )
    }

    #[test]
    fn paired_ids_are_mapped_before_definitions_are_compared() {
        let (src_ws, tgt_ws) = (guid(100), guid(200));
        let (d_lake, t_lake) = (guid(5), guid(15));
        let dev = vec![
            si(&guid(1), "GoldLoad", "DataPipeline", None, Some(&guid(11))),
            si(&d_lake, "Gold", "Lakehouse", None, Some(&t_lake)),
        ];
        let test = vec![
            si(&guid(11), "GoldLoad", "DataPipeline", Some(&guid(1)), None),
            si(&t_lake, "Gold", "Lakehouse", Some(&d_lake), None),
        ];
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let src_text = format!(
            r#"{{"artifactId":"{}","workspaceId":"{}"}}"#,
            d_lake.to_uppercase(),
            src_ws
        );
        let same = format!(r#"{{"artifactId":"{t_lake}","workspaceId":"{tgt_ws}"}}"#);
        let source = snap(&src_ws, vec![(&guid(1), "GoldLoad", Some(&src_text))]);
        let target = snap(&tgt_ws, vec![(&guid(11), "GoldLoad", Some(&same))]);
        let defs = StageDefinitions {
            source: &source,
            target: &target,
        };
        let cmp = compare_stages(&stages, 0, 1, Some(&defs), 100);
        let row = cmp.rows.iter().find(|r| r.name() == "GoldLoad").unwrap();
        assert_eq!(row.status, StageStatus::Same);

        let changed = format!(r#"{{"artifactId":"{t_lake}","workspaceId":"{tgt_ws}","x":1}}"#);
        let target = snap(&tgt_ws, vec![(&guid(11), "GoldLoad", Some(&changed))]);
        let defs = StageDefinitions {
            source: &source,
            target: &target,
        };
        let cmp = compare_stages(&stages, 0, 1, Some(&defs), 100);
        let row = cmp.rows.iter().find(|r| r.name() == "GoldLoad").unwrap();
        assert_eq!(row.status, StageStatus::Different);
        assert_eq!(row.parts.len(), 1);

        let target = snap(&tgt_ws, vec![(&guid(11), "GoldLoad", None)]);
        let defs = StageDefinitions {
            source: &source,
            target: &target,
        };
        let cmp = compare_stages(&stages, 0, 1, Some(&defs), 100);
        let row = cmp.rows.iter().find(|r| r.name() == "GoldLoad").unwrap();
        assert_eq!(row.status, StageStatus::NoAccess);
    }

    #[test]
    fn id_mapping_keeps_longer_hex_runs_intact() {
        let mut map = BTreeMap::new();
        map.insert(guid(1), guid(2));
        let text = format!("x {} y a{} {}f", guid(1), guid(1), guid(1));
        assert_eq!(
            map_ids(&text, &map),
            format!("x {} y a{} {}f", guid(2), guid(1), guid(1))
        );
    }

    #[test]
    fn id_mapping_survives_text_that_is_not_ascii() {
        let mut map = BTreeMap::new();
        map.insert(guid(1), guid(2));
        // A hex digit, then text whose 36th byte falls inside a character:
        // this used to slice the string there and panic.
        for text in [
            "# a 日本語のコメントです。これはテストです。データを読み込む",
            "# café déjà vu: ça coûte 3 € à l'été, d'après l'équipe données",
            "print('done 🎉🎉🎉🎉🎉🎉🎉🎉🎉🎉🎉 e 🚀🚀🚀🚀🚀🚀🚀🚀🚀🚀')",
            "f 🙂",
            "",
        ] {
            let mapped = map_ids(text, &map);
            assert_eq!(mapped, text);
            assert!(
                matches!(mapped, Cow::Borrowed(_)),
                "nothing to copy: {text}"
            );
        }
        // IDs right next to multi-byte characters are still replaced, in
        // any letter case, and everything around them is kept.
        let text = format!(
            "読み込む{}。🚀{}🎉 é{} a日本{}",
            guid(1),
            guid(1).to_uppercase(),
            guid(1),
            guid(3)
        );
        assert_eq!(
            map_ids(&text, &map),
            format!(
                "読み込む{}。🚀{}🎉 é{} a日本{}",
                guid(2),
                guid(2),
                guid(2),
                guid(3)
            )
        );
        // Every prefix of a mixed text: no window position can panic.
        let mixed = format!("a🙂b {} é日本語 c0ffee {}", guid(1), guid(1));
        for (end, _) in mixed.char_indices() {
            let _ = map_ids(&mixed[..end], &map);
        }
    }

    #[test]
    fn stages_whose_definitions_hold_cjk_and_emoji_compare_without_panicking() {
        let (src_ws, tgt_ws) = (guid(100), guid(200));
        let (d_lake, t_lake) = (guid(5), guid(15));
        let dev = vec![
            si(&guid(1), "GoldLoad", "DataPipeline", None, Some(&guid(11))),
            si(&d_lake, "Gold", "Lakehouse", None, Some(&t_lake)),
        ];
        let test = vec![
            si(&guid(11), "GoldLoad", "DataPipeline", Some(&guid(1)), None),
            si(&t_lake, "Gold", "Lakehouse", Some(&d_lake), None),
        ];
        let body = |lake: &str, note: &str| {
            format!(
                "# a 日本語のコメントです。これはテストです。データを読み込む 🚀\nlake = '{lake}'\n# {note}\n"
            )
        };
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let source = snap(
            &src_ws,
            vec![(&guid(1), "GoldLoad", Some(&body(&d_lake, "同じ")))],
        );
        let same = snap(
            &tgt_ws,
            vec![(&guid(11), "GoldLoad", Some(&body(&t_lake, "同じ")))],
        );
        let different = snap(
            &tgt_ws,
            vec![(&guid(11), "GoldLoad", Some(&body(&t_lake, "違う")))],
        );
        let status = |target: &Snapshot| {
            let defs = StageDefinitions {
                source: &source,
                target,
            };
            let cmp = compare_stages(&stages, 0, 1, Some(&defs), 100);
            let row = cmp.rows.iter().find(|r| r.name() == "GoldLoad").unwrap();
            (row.status, row.parts.len())
        };
        assert_eq!(status(&same), (StageStatus::Same, 0));
        assert_eq!(status(&different), (StageStatus::Different, 1));
    }

    #[test]
    fn a_platform_part_and_a_repeated_item_do_not_make_a_difference() {
        let (src_ws, tgt_ws) = (guid(100), guid(200));
        let dev = vec![si(&guid(1), "Load", "DataPipeline", None, Some(&guid(11)))];
        let test = vec![si(&guid(11), "Load", "DataPipeline", Some(&guid(1)), None)];
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let with_platform = |mut s: Snapshot, platform: &str| {
            s.items[0].parts.push(SnapshotPart {
                path: ".platform".into(),
                sha256: platform.into(),
                size: platform.len(),
                text: Some(platform.into()),
            });
            s
        };
        let source = with_platform(
            snap(&src_ws, vec![(&guid(1), "Load", Some("{\"a\":1}"))]),
            "dev logical id",
        );
        let mut target = with_platform(
            snap(&tgt_ws, vec![(&guid(11), "Load", Some("{\"a\":1}"))]),
            "test logical id",
        );
        // The same item listed again, in upper case: the first one is used.
        let mut again = target.items[0].clone();
        again.key.item_id = again.key.item_id.to_uppercase();
        again.parts[0].text = Some("{\"a\":2}".into());
        target.items.push(again);
        let defs = StageDefinitions {
            source: &source,
            target: &target,
        };
        let cmp = compare_stages(&stages, 0, 1, Some(&defs), 100);
        assert_eq!(cmp.rows[0].status, StageStatus::Same);
        assert!(cmp.rows[0].parts.is_empty());
    }

    #[test]
    fn an_empty_stage_is_not_pairing_left_unreported() {
        // Nothing was ever deployed to Test: there is nothing to pair, so
        // neither missing access nor a guess is reported.
        let dev = vec![
            si(&guid(1), "GoldLoad", "DataPipeline", None, None),
            si(&guid(2), "Gold", "Lakehouse", None, None),
        ];
        let test: Vec<StageItem> = Vec::new();
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        for (a, b) in [(0, 1), (1, 0)] {
            let p = pair_stages(&stages, a, b);
            assert!(!p.pairing_not_reported);
            assert!(p.pairs.is_empty());
        }
        let cmp = compare_stages(&stages, 0, 1, None, 100);
        assert!(!cmp.pairing_not_reported);
        assert_eq!(cmp.count(StageStatus::NotDeployed), 2);
        let (pipeline, source, target) = (
            DeploymentPipeline {
                id: guid(900),
                display_name: "Sales".into(),
                description: None,
            },
            stage(&guid(901), 0, Some(&guid(100))),
            stage(&guid(902), 1, Some(&guid(200))),
        );
        let md = comparison_markdown(&pipeline, &source, &target, &cmp);
        assert!(!md.contains("guess"), "{md}");

        // Both stages hold items and no link was sent either way: that is
        // either no deployment yet or missing access, and the note says so.
        let test = vec![si(&guid(11), "GoldLoad", "DataPipeline", None, None)];
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let cmp = compare_stages(&stages, 0, 1, None, 100);
        assert!(cmp.pairing_not_reported);
        let md = comparison_markdown(&pipeline, &source, &target, &cmp);
        assert!(
            md.contains("either nothing was deployed between them yet"),
            "{md}"
        );
        assert!(md.contains("which is a guess"), "{md}");
    }

    fn stage(id: &str, order: u32, workspace: Option<&str>) -> PipelineStage {
        PipelineStage {
            id: id.into(),
            order,
            display_name: format!("Stage {order}"),
            description: None,
            workspace_id: workspace.map(Into::into),
            workspace_name: None,
            is_public: false,
        }
    }

    fn read_items(stage_id: &str, items: &[StageItem]) -> StageItems {
        StageItems {
            stage_id: stage_id.into(),
            items: Ok(Listing {
                items: items.to_vec(),
                complete: true,
            }),
        }
    }

    #[test]
    fn workspace_pairs_need_only_the_stages_on_the_way() {
        let (dev, test, prod) = three_stages();
        let (dev_ws, test_ws, prod_ws) = (guid(100), guid(200), guid(300));
        let (s_dev, s_test, s_prod) = (guid(901), guid(902), guid(903));
        let dev_to_test = BTreeMap::from([(guid(1), guid(11)), (guid(2), guid(12))]);

        // Prod has no workspace assigned, so its items were never listed.
        let stages = vec![
            stage(&s_dev, 0, Some(&dev_ws)),
            stage(&s_test, 1, Some(&test_ws)),
            stage(&s_prod, 2, None),
        ];
        let listed = vec![read_items(&s_dev, &dev), read_items(&s_test, &test)];
        assert_eq!(
            workspace_pairs(&stages, &listed, &dev_ws, &test_ws),
            Some(dev_to_test.clone())
        );

        // Prod is assigned but its listing failed: Dev and Test still pair.
        let stages = vec![
            stage(&s_dev, 0, Some(&dev_ws)),
            stage(&s_test, 1, Some(&test_ws)),
            stage(&s_prod, 2, Some(&prod_ws)),
        ];
        let denied = || StageItems {
            stage_id: s_prod.clone(),
            items: Err(ApiError::Forbidden {
                message: "no access".into(),
                request_id: None,
            }),
        };
        let listed = vec![
            read_items(&s_dev, &dev),
            read_items(&s_test, &test),
            denied(),
        ];
        assert_eq!(
            workspace_pairs(&stages, &listed, &dev_ws, &test_ws),
            Some(dev_to_test)
        );
        assert_eq!(
            workspace_pairs(&stages, &listed, &test_ws, &dev_ws),
            Some(BTreeMap::from([(guid(11), guid(1)), (guid(12), guid(2))]))
        );
        // A stage that is one of the two, or between them, must be read.
        assert_eq!(workspace_pairs(&stages, &listed, &test_ws, &prod_ws), None);
        let test_unread = vec![read_items(&s_dev, &dev), read_items(&s_prod, &prod)];
        assert_eq!(
            workspace_pairs(&stages, &test_unread, &dev_ws, &prod_ws),
            None
        );
        // All three read: Dev pairs with Prod through Test.
        let listed = vec![
            read_items(&s_dev, &dev),
            read_items(&s_test, &test),
            read_items(&s_prod, &prod),
        ];
        assert_eq!(
            workspace_pairs(&stages, &listed, &dev_ws, &prod_ws),
            Some(BTreeMap::from([(guid(1), guid(21))]))
        );
        // A workspace that is no stage of this pipeline.
        assert_eq!(workspace_pairs(&stages, &listed, &dev_ws, &guid(999)), None);
    }

    #[test]
    fn stage_labels_override_the_name_heuristic() {
        let inv = DeploymentInventory {
            pipelines: vec![PipelineSummary {
                pipeline: DeploymentPipeline {
                    id: "p".into(),
                    display_name: "Sales".into(),
                    description: None,
                },
                stages: Ok(vec![
                    PipelineStage {
                        id: "s0".into(),
                        order: 0,
                        display_name: "Build".into(),
                        description: None,
                        workspace_id: Some("WS-A".into()),
                        workspace_name: None,
                        is_public: false,
                    },
                    PipelineStage {
                        id: "s1".into(),
                        order: 1,
                        display_name: "Validation".into(),
                        description: None,
                        workspace_id: Some("ws-b".into()),
                        workspace_name: None,
                        is_public: false,
                    },
                    PipelineStage {
                        id: "s2".into(),
                        order: 2,
                        display_name: "Live".into(),
                        description: None,
                        workspace_id: None,
                        workspace_name: None,
                        is_public: false,
                    },
                ]),
            }],
            complete: true,
            observed_at: chrono::Utc::now(),
        };
        let assignments = stage_assignments(&inv);
        assert_eq!(assignments.len(), 2);
        let mut ws = vec![Workspace {
            id: "ws-a".into(),
            display_name: "Sales [Prod]".into(),
            description: None,
            capacity_id: None,
            environment: crate::model::environment_from_name("Sales [Prod]"),
        }];
        apply_stage_labels(&mut ws, &assignments);
        let label = ws[0].environment.unwrap();
        assert_eq!(label.environment, Environment::Dev, "first stage");
        assert_eq!(label.source, LabelSource::DeploymentStage);
        assert_eq!(assignments["ws-b"].environment, Environment::Test);
    }

    #[test]
    fn markdown_states_counts_and_the_guess() {
        let dev = vec![si(&guid(1), "A|B", "Report", None, None)];
        let test = vec![si(&guid(11), "A|B", "Report", None, None)];
        let stages: Vec<&[StageItem]> = vec![&dev, &test];
        let cmp = compare_stages(&stages, 0, 1, None, 100);
        let stage = |id: &str, n: &str, o| PipelineStage {
            id: id.into(),
            order: o,
            display_name: n.into(),
            description: None,
            workspace_id: None,
            workspace_name: None,
            is_public: false,
        };
        let md = comparison_markdown(
            &DeploymentPipeline {
                id: "p".into(),
                display_name: "Sales".into(),
                description: None,
            },
            &stage("a", "Development", 0),
            &stage("b", "Test", 1),
            &cmp,
        )
        .replace("\r\n", "\n");
        assert!(md.contains("In both 1"));
        assert!(md.contains("Not deployed 0"));
        assert!(md.contains("which is a guess"));
        assert!(md.contains("A\\|B"));
        assert!(md.contains("Name (guess)"));
    }
}
