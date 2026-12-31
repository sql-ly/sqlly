//! Environments section: deployment pipelines, stage comparison, deployment
//! history and references to other environments. Read only: nothing here
//! deploys, and nothing loads until the user asks.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use gpui::{AnyElement, Context, Div, FontWeight, ParentElement, Styled, div, prelude::*, px};
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::{Disableable as _, IconName, Selectable as _, Sizable as _};
use sqlly_fabric::cross_env::{EnvFinding, EnvIndex, FindingKind, FindingLocation, workspace_envs};
use sqlly_fabric::definition::DecodedDefinition;
use sqlly_fabric::deployment::{
    DeploymentInventory, DeploymentOperation, OperationStatus, PairBasis, PipelineDetail,
    PipelineStage, PreDeploymentState, STAGE_STATUS_ORDER, StageAssignment, StageComparison,
    StageDefinitions, StageItem, StageStatus, apply_stage_labels, compare_stages,
    comparison_markdown, stage_assignments,
};
use sqlly_fabric::snapshot::{DefinitionStatus, Snapshot, build_snapshot, snapshot_item};
use sqlly_fabric::{FactSource, Item, ResourceKey, Workspace};

use super::state::{Failure, Load, MAX_DIFF_LINES, Mode, Section, StudioState};
use super::{
    FabricStudioView, SECTION_MAX_WIDTH, api_error_line, disabled_reason, env_label, failure_line,
    failure_text, glyph, item_type_label, mono, primary_button, s, utc, workspace_title,
};
use crate::localization::{format as tf, text as t};
use crate::theme::Theme;

/// Label of the sample tenant's Prod snapshot (translated at render time).
pub const SAMPLE_PROD_LABEL: &str = "sample:prod-now";

/// Fold ids of stage comparison diffs start here so they never collide
/// with the snapshot comparison's item indices.
const STAGE_FOLD_BASE: usize = 1 << 20;

/// Items per stage whose definitions one comparison reads.
#[cfg(not(target_arch = "wasm32"))]
const STAGE_DEFINITION_BUDGET: usize = 40;

/// Definitions read for the stage pair being compared.
pub struct CapturedStages {
    pub pipeline_id: String,
    pub source_stage_id: String,
    pub target_stage_id: String,
    pub source: Snapshot,
    pub target: Snapshot,
}

pub struct EnvState {
    pub pipelines: Load<DeploymentInventory>,
    pub selected: Option<String>,
    pub details: BTreeMap<String, Load<PipelineDetail>>,
    /// Stage indices (pipeline order) of the comparison.
    pub source: usize,
    pub target: usize,
    pub captured: Option<CapturedStages>,
    pub capture: Load<()>,
    pub progress: Option<(usize, usize)>,
    pub comparison: Option<StageComparison>,
    pub comparison_findings: Vec<EnvFinding>,
    /// References to other environments in the snapshot comparison's
    /// After snapshot.
    pub snapshot_findings: Vec<EnvFinding>,
    pub expanded_rows: BTreeSet<usize>,
    pub expanded_ops: BTreeSet<String>,
    pub op_details: BTreeMap<String, Load<DeploymentOperation>>,
    /// Lowercase workspace id to its pipeline stage.
    pub assignments: BTreeMap<String, StageAssignment>,
}

impl Default for EnvState {
    fn default() -> Self {
        Self {
            pipelines: Load::NotLoaded,
            selected: None,
            details: BTreeMap::new(),
            source: 0,
            target: 0,
            captured: None,
            capture: Load::NotLoaded,
            progress: None,
            comparison: None,
            comparison_findings: Vec::new(),
            snapshot_findings: Vec::new(),
            expanded_rows: BTreeSet::new(),
            expanded_ops: BTreeSet::new(),
            op_details: BTreeMap::new(),
            assignments: BTreeMap::new(),
        }
    }
}

/// What the Environments page lists, top to bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EnvEntry {
    /// Everything above the comparison's rows.
    Top,
    /// Row `0` of the stage comparison, plus whether it is expanded so
    /// [`EntryList::sync`] splices its cached row height on toggle.
    StageRow(usize, bool),
    /// The deployment history's title and notes.
    HistoryHead,
    /// Deployment `0` of the history, plus whether its item list is expanded.
    Operation(usize, bool),
    /// The page's bottom padding.
    Foot,
}

/// The entries of the page for `env`: comparison rows only when two
/// different stages whose items were read are compared, the history only
/// once the pipeline's detail is read.
pub(super) fn env_entries(env: &EnvState) -> Vec<EnvEntry> {
    let mut entries = vec![EnvEntry::Top];
    if let (Some(stages), Some(detail)) = (env.stages(), env.detail()) {
        if env.source != env.target
            && EnvState::stage_lists(stages, detail).is_ok()
            && let Some(cmp) = &env.comparison
        {
            entries.extend(
                (0..cmp.rows.len())
                    .map(|ix| EnvEntry::StageRow(ix, env.expanded_rows.contains(&ix))),
            );
        }
        entries.push(EnvEntry::HistoryHead);
        if let Ok(ops) = &detail.operations {
            entries.extend(
                ops.iter()
                    .enumerate()
                    .map(|(ix, op)| EnvEntry::Operation(ix, env.expanded_ops.contains(&op.id))),
            );
        }
    }
    entries.push(EnvEntry::Foot);
    entries
}

impl EnvState {
    /// Requests in flight when the state is set aside never report back.
    pub fn settle(&mut self) {
        if self.pipelines.is_loading() {
            self.pipelines = Load::NotLoaded;
        }
        self.details.retain(|_, d| !d.is_loading());
        self.op_details.retain(|_, d| !d.is_loading());
        if self.capture.is_loading() {
            self.capture = Load::NotLoaded;
        }
        self.progress = None;
    }

    /// Stages of the selected pipeline, in order.
    pub fn stages(&self) -> Option<&[PipelineStage]> {
        let id = self.selected.as_ref()?;
        self.pipelines
            .ready()?
            .pipelines
            .iter()
            .find(|p| &p.pipeline.id == id)?
            .stages
            .as_ref()
            .ok()
            .map(Vec::as_slice)
    }

    pub fn detail(&self) -> Option<&PipelineDetail> {
        self.details.get(self.selected.as_ref()?)?.ready()
    }

    /// Each stage's items, aligned with [`Self::stages`]; a stage with no
    /// workspace has none. `Err` names the first stage that failed.
    fn stage_lists<'a>(
        stages: &'a [PipelineStage],
        detail: &'a PipelineDetail,
    ) -> Result<Vec<&'a [StageItem]>, &'a PipelineStage> {
        stages
            .iter()
            .map(|stage| {
                if stage.workspace_id.is_none() {
                    return Ok(&[][..]);
                }
                detail
                    .stage_items
                    .iter()
                    .find(|si| si.stage_id == stage.id)
                    .and_then(|si| si.items.as_ref().ok())
                    .map(|l| l.items.as_slice())
                    .ok_or(stage)
            })
            .collect()
    }

    /// Picks a pipeline: compares its first stage with its last.
    pub fn select_pipeline(&mut self, id: String) {
        self.selected = Some(id);
        let n = self.stages().map_or(0, <[_]>::len);
        self.source = 0;
        self.target = n.saturating_sub(1);
        self.reset_comparison();
    }

    pub fn set_source(&mut self, ix: usize) {
        if self.target == ix {
            self.target = self.source;
        }
        self.source = ix;
        self.reset_comparison();
    }

    pub fn set_target(&mut self, ix: usize) {
        if self.source == ix {
            self.source = self.target;
        }
        self.target = ix;
        self.reset_comparison();
    }

    fn reset_comparison(&mut self) {
        self.expanded_rows.clear();
        if self.captured.as_ref().is_some_and(|c| {
            let ids = self.stage_ids();
            ids != Some((c.source_stage_id.clone(), c.target_stage_id.clone()))
                || Some(&c.pipeline_id) != self.selected.as_ref()
        }) {
            self.captured = None;
        }
        if !self.capture.is_loading() {
            self.capture = Load::NotLoaded;
        }
    }

    /// `(source stage id, target stage id)` of the comparison.
    pub fn stage_ids(&self) -> Option<(String, String)> {
        let stages = self.stages()?;
        Some((
            stages.get(self.source)?.id.clone(),
            stages.get(self.target)?.id.clone(),
        ))
    }

    /// Declared pairs between two workspaces' items (before id to after id),
    /// from any loaded pipeline holding both as stages. Empty when none.
    pub fn workspace_pairs(&self, before_ws: &str, after_ws: &str) -> BTreeMap<String, String> {
        let Some(inv) = self.pipelines.ready() else {
            return BTreeMap::new();
        };
        for p in &inv.pipelines {
            let (Ok(stages), Some(Load::Ready(detail))) =
                (&p.stages, self.details.get(&p.pipeline.id))
            else {
                continue;
            };
            if let Some(pairs) = sqlly_fabric::deployment::workspace_pairs(
                stages,
                &detail.stage_items,
                before_ws,
                after_ws,
            ) {
                return pairs;
            }
        }
        BTreeMap::new()
    }
}

/// Snapshot of `items` in `ws` from definitions already decoded, for the
/// sample tenant (and tests).
fn snapshot_from_loaded(
    ws: &Workspace,
    items: &[Item],
    definitions: &BTreeMap<ResourceKey, Load<std::sync::Arc<DecodedDefinition>>>,
    source: FactSource,
) -> Snapshot {
    let snap_items = items
        .iter()
        .map(|item| match definitions.get(&item.key) {
            Some(Load::Ready(def)) => snapshot_item(item, DefinitionStatus::Captured, Some(def)),
            Some(Load::Failed(Failure::Api(sqlly_fabric::rest::ApiError::Forbidden {
                message,
                ..
            }))) => snapshot_item(item, DefinitionStatus::Denied(message.clone()), None),
            Some(Load::Failed(_)) => {
                snapshot_item(item, DefinitionStatus::Failed(String::new()), None)
            }
            _ => snapshot_item(item, DefinitionStatus::NotSupported, None),
        })
        .collect();
    build_snapshot(
        "",
        Utc::now(),
        ws.id.clone(),
        ws.display_name.clone(),
        snap_items,
        true,
        Vec::new(),
        source,
    )
}

/// The `Item` a stage item stands for, in its stage's workspace.
fn stage_item_as_item(ws: &str, si: &StageItem) -> Item {
    Item {
        key: ResourceKey {
            workspace_id: ws.to_string(),
            item_id: si.item_id.clone(),
        },
        item_type: si.item_type.clone(),
        display_name: si.display_name.clone(),
        description: None,
        folder_id: None,
    }
}

impl StudioState {
    /// Index over the loaded inventory for the cross-environment scan.
    fn with_env_index<R>(&self, f: impl FnOnce(&EnvIndex<'_>) -> R) -> Option<R> {
        let inv = self.inventory.ready()?;
        let envs = workspace_envs(&inv.workspaces, &self.envs.assignments);
        let index = EnvIndex::new(&inv.items, &inv.workspaces, &envs);
        Some(f(&index))
    }

    /// References to other environments in one loaded definition.
    pub fn item_env_findings(&self, key: &ResourceKey) -> Vec<EnvFinding> {
        let Some(Load::Ready(def)) = self.definitions.get(key) else {
            return Vec::new();
        };
        self.with_env_index(|index| index.scan_definitions(&[(key.clone(), def)]))
            .unwrap_or_default()
    }

    /// Recomputes the findings shown with the snapshot and stage
    /// comparisons, and the stage comparison itself.
    pub fn refresh_env_findings(&mut self) {
        let after = self.after.and_then(|ix| self.snapshots.get(ix));
        self.envs.snapshot_findings = after
            .and_then(|snap| self.with_env_index(|index| index.scan_snapshot(snap)))
            .unwrap_or_default();
        self.recompute_stage_comparison();
    }

    pub fn recompute_stage_comparison(&mut self) {
        let (comparison, findings) = {
            let env = &self.envs;
            let (Some(stages), Some(detail)) = (env.stages(), env.detail()) else {
                self.envs.comparison = None;
                self.envs.comparison_findings.clear();
                return;
            };
            let Ok(lists) = EnvState::stage_lists(stages, detail) else {
                self.envs.comparison = None;
                self.envs.comparison_findings.clear();
                return;
            };
            if env.source == env.target {
                self.envs.comparison = None;
                self.envs.comparison_findings.clear();
                return;
            }
            let captured = env.captured.as_ref().filter(|c| {
                Some((c.source_stage_id.clone(), c.target_stage_id.clone())) == env.stage_ids()
            });
            let defs = captured.map(|c| StageDefinitions {
                source: &c.source,
                target: &c.target,
            });
            let cmp = compare_stages(
                &lists,
                env.source,
                env.target,
                defs.as_ref(),
                MAX_DIFF_LINES,
            );
            let findings = captured
                .and_then(|c| {
                    self.with_env_index(|index| {
                        let mut all = index.scan_snapshot(&c.source);
                        all.extend(index.scan_snapshot(&c.target));
                        all.sort();
                        all.dedup();
                        all
                    })
                })
                .unwrap_or_default();
            (cmp, findings)
        };
        self.envs.comparison = Some(comparison);
        self.envs.comparison_findings = findings;
    }

    /// Stores loaded pipelines: labels workspaces from their stages and
    /// selects the first pipeline.
    pub fn set_pipelines(&mut self, inv: DeploymentInventory) {
        self.envs.assignments = stage_assignments(&inv);
        if let Load::Ready(inventory) = &mut self.inventory {
            apply_stage_labels(&mut inventory.workspaces, &self.envs.assignments);
        }
        let first = inv.pipelines.first().map(|p| p.pipeline.id.clone());
        self.envs.pipelines = Load::Ready(inv);
        // A (re)load reads stage items and history again.
        self.envs.details.clear();
        self.envs.op_details.clear();
        self.envs.expanded_ops.clear();
        if let Some(id) = first {
            self.envs.select_pipeline(id);
        }
        self.recompute_diff();
    }

    /// Stores one pipeline's stage items and history.
    pub fn set_pipeline_detail(&mut self, id: String, detail: Load<PipelineDetail>) {
        self.envs.details.insert(id, detail);
        self.recompute_diff();
    }

    /// Fills the Environments section from the sample tenant: its pipeline,
    /// stage labels, and a Prod snapshot to compare with Dev.
    pub fn load_sample_envs(&mut self, sample: &sqlly_fabric::sample::SampleDeployment) {
        self.set_pipelines(sample.inventory.clone());
        for d in &sample.details {
            self.envs
                .details
                .insert(d.pipeline_id.clone(), Load::Ready(d.clone()));
        }
        if let Some(inv) = self.inventory.ready()
            && let Some(prod) = inv
                .workspaces
                .iter()
                .find(|w| {
                    w.environment
                        .is_some_and(|l| l.environment == sqlly_fabric::Environment::Prod)
                })
                .cloned()
        {
            let items: Vec<Item> = inv.items_in(&prod.id).cloned().collect();
            let mut snap =
                snapshot_from_loaded(&prod, &items, &self.definitions, FactSource::SampleData);
            snap.label = SAMPLE_PROD_LABEL.to_string();
            if let Some(newest) = self.snapshots.last() {
                snap.captured_at = newest.captured_at;
            }
            // Listed without changing the Before/After choice.
            self.snapshots.push(std::sync::Arc::new(snap));
            self.snap_rev += 1;
        }
        self.recompute_diff();
    }

    /// Definitions for the sample's stage comparison, from the sample's
    /// loaded definitions.
    fn capture_sample_stages(&mut self) {
        let Some((source_id, target_id)) = self.envs.stage_ids() else {
            return;
        };
        let Some(stages) = self.envs.stages() else {
            return;
        };
        let Some(inv) = self.inventory.ready() else {
            return;
        };
        let snap = |stage_id: &str| -> Option<Snapshot> {
            let stage = stages.iter().find(|s| s.id == stage_id)?;
            let ws = inv.workspace(stage.workspace_id.as_deref()?)?;
            let items: Vec<Item> = inv.items_in(&ws.id).cloned().collect();
            Some(snapshot_from_loaded(
                ws,
                &items,
                &self.definitions,
                FactSource::SampleData,
            ))
        };
        let (Some(source), Some(target)) = (snap(&source_id), snap(&target_id)) else {
            return;
        };
        self.envs.captured = Some(CapturedStages {
            pipeline_id: self.envs.selected.clone().unwrap_or_default(),
            source_stage_id: source_id,
            target_stage_id: target_id,
            source,
            target,
        });
        self.recompute_stage_comparison();
    }
}

/// Status word of a stage comparison row.
fn status_key(s: StageStatus) -> &'static str {
    match s {
        StageStatus::NotDeployed => "fabric_studio.environments.status_not_deployed",
        StageStatus::OnlyInTarget => "fabric_studio.environments.status_only_in_target",
        StageStatus::Different => "fabric_studio.environments.status_different",
        StageStatus::NoAccess => "fabric_studio.environments.status_no_access",
        StageStatus::Same => "fabric_studio.environments.status_same",
        StageStatus::InBoth => "fabric_studio.environments.status_in_both",
    }
}

fn status_tooltip_key(s: StageStatus) -> &'static str {
    match s {
        StageStatus::NotDeployed => "fabric_studio.environments.status_not_deployed_tooltip",
        StageStatus::OnlyInTarget => "fabric_studio.environments.status_only_in_target_tooltip",
        StageStatus::Different => "fabric_studio.environments.status_different_tooltip",
        StageStatus::NoAccess => "fabric_studio.environments.status_no_access_tooltip",
        StageStatus::Same => "fabric_studio.environments.status_same_tooltip",
        StageStatus::InBoth => "fabric_studio.environments.status_in_both_tooltip",
    }
}

fn op_status_text(s: &OperationStatus) -> String {
    match s {
        OperationStatus::NotStarted => t("fabric_studio.environments.op_status_not_started"),
        OperationStatus::Running => t("fabric_studio.environments.op_status_running"),
        OperationStatus::Succeeded => t("fabric_studio.environments.op_status_succeeded"),
        OperationStatus::Failed => t("fabric_studio.environments.op_status_failed"),
        OperationStatus::Other(raw) => raw.clone(),
    }
}

fn pre_state_text(s: &PreDeploymentState) -> String {
    match s {
        PreDeploymentState::New => t("fabric_studio.environments.pre_new"),
        PreDeploymentState::Different => t("fabric_studio.environments.pre_different"),
        PreDeploymentState::NoDifference => t("fabric_studio.environments.pre_no_difference"),
        PreDeploymentState::Other(raw) => raw.clone(),
    }
}

fn op_glyph(s: &OperationStatus) -> gpui_component::Icon {
    match s {
        OperationStatus::Succeeded => glyph(IconName::CircleCheck, Theme::success()),
        OperationStatus::Failed => glyph(IconName::CircleX, Theme::error()),
        OperationStatus::Running | OperationStatus::NotStarted => {
            glyph(IconName::Loader, Theme::info())
        }
        OperationStatus::Other(_) => glyph(IconName::Info, Theme::text_dim()),
    }
}

/// A count Fabric may leave out: "not reported", never 0.
fn count_text(n: Option<u64>) -> String {
    n.map(|n| n.to_string())
        .unwrap_or_else(|| t("fabric_studio.environments.count_not_reported"))
}

impl FabricStudioView {
    // ---- actions -----------------------------------------------------------

    pub(super) fn load_pipelines(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. }) || self.state.envs.pipelines.is_loading() {
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.state.envs.pipelines = Load::Loading;
            cx.notify();
            self.with_token(
                super::Op::Plain,
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    client.load_deployment_inventory(Utc::now()).await
                },
                |this, result, cx| match result {
                    Ok(Ok(inv)) => {
                        this.state.set_pipelines(inv);
                        this.load_selected_detail(cx);
                    }
                    Ok(Err(e)) => this.state.envs.pipelines = Load::Failed(Failure::Api(e)),
                    Err(f) => this.state.envs.pipelines = Load::Failed(f),
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = cx;
    }

    /// Reads the selected pipeline's stage items and history once.
    pub(super) fn load_selected_detail(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. }) {
            return;
        }
        let Some(id) = self.state.envs.selected.clone() else {
            return;
        };
        if self.state.envs.details.contains_key(&id) {
            return;
        }
        let Some(stages) = self.state.envs.stages().map(<[_]>::to_vec) else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.state.envs.details.insert(id.clone(), Load::Loading);
            cx.notify();
            self.with_token(
                super::Op::Plain,
                cx,
                {
                    let id = id.clone();
                    async move |live, _progress| {
                        let client = live.client();
                        Ok::<_, sqlly_fabric::rest::ApiError>(
                            client.load_pipeline_detail(&id, &stages).await,
                        )
                    }
                },
                // Stored under the pipeline that was asked for, not the one
                // selected when the answer arrives.
                move |this, result, _cx| {
                    let load = match result {
                        Ok(Ok(detail)) => Load::Ready(detail),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.state.set_pipeline_detail(id, load);
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, stages);
    }

    pub(super) fn pick_pipeline(&mut self, id: String, cx: &mut Context<Self>) {
        self.state.envs.select_pipeline(id);
        self.state.recompute_stage_comparison();
        self.load_selected_detail(cx);
        cx.notify();
    }

    fn pick_stage(&mut self, target: bool, ix: usize, cx: &mut Context<Self>) {
        if target {
            self.state.envs.set_target(ix);
        } else {
            self.state.envs.set_source(ix);
        }
        self.state.recompute_stage_comparison();
        cx.notify();
    }

    /// Reads definitions of the items in both stages (paired rows only) and
    /// compares them. The sample tenant uses its own definitions.
    fn compare_stage_definitions(&mut self, cx: &mut Context<Self>) {
        if self.state.envs.capture.is_loading() {
            return;
        }
        if self.state.is_sample() {
            self.state.capture_sample_stages();
            cx.notify();
            return;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let (Some(stages), Some(cmp), Some(pipeline_id)) = (
                self.state.envs.stages().map(<[_]>::to_vec),
                self.state.envs.comparison.as_ref(),
                self.state.envs.selected.clone(),
            ) else {
                return;
            };
            let (Some(source), Some(target)) = (
                stages.get(self.state.envs.source).cloned(),
                stages.get(self.state.envs.target).cloned(),
            ) else {
                return;
            };
            let (Some(source_ws), Some(target_ws)) =
                (source.workspace_id.clone(), target.workspace_id.clone())
            else {
                return;
            };
            let supported = |si: &StageItem| {
                sqlly_fabric::documented_support(
                    &si.item_type,
                    sqlly_fabric::Operation::ReadDefinition,
                ) == sqlly_fabric::Support::Supported
            };
            let paired: Vec<(StageItem, StageItem)> = cmp
                .rows
                .iter()
                .filter_map(|r| Some((r.source.clone()?, r.target.clone()?)))
                .filter(|(s, _)| supported(s))
                .take(STAGE_DEFINITION_BUDGET)
                .collect();
            let source_items: Vec<Item> = paired
                .iter()
                .map(|(s, _)| stage_item_as_item(&source_ws, s))
                .collect();
            let target_items: Vec<Item> = paired
                .iter()
                .map(|(_, t)| stage_item_as_item(&target_ws, t))
                .collect();
            let source_name = source.workspace_name.clone().unwrap_or_default();
            let target_name = target.workspace_name.clone().unwrap_or_default();
            self.state.envs.capture = Load::Loading;
            self.state.envs.progress = None;
            cx.notify();
            self.with_token(
                super::Op::Environments,
                cx,
                async move |live, progress| {
                    use sqlly_fabric::rest::ApiError;
                    let client = live.client();
                    let keys: Vec<ResourceKey> = source_items
                        .iter()
                        .chain(&target_items)
                        .map(|i| i.key.clone())
                        .collect();
                    let total = keys.len();
                    let report = |done: usize| progress.set(done, total);
                    report(0);
                    let mut done = 0;
                    let mut read: BTreeMap<ResourceKey, Result<_, ApiError>> = client
                        .get_definitions(&keys, super::DEFINITION_CONCURRENCY, |_, _| {
                            done += 1;
                            report(done);
                        })
                        .await
                        .into_iter()
                        .collect();
                    if let Some(e @ ApiError::Throttled { .. }) =
                        read.values().find_map(|r| r.as_ref().err()).cloned()
                    {
                        return Err(e);
                    }
                    let mut snap = |items: &[Item], ws: &str, name: &str| {
                        let out = items
                            .iter()
                            .map(|item| match read.remove(&item.key) {
                                Some(Ok(raw)) => {
                                    let dec = sqlly_fabric::definition::decode_definition(
                                        &raw,
                                        super::state::MAX_PART_BYTES,
                                    );
                                    snapshot_item(item, DefinitionStatus::Captured, Some(&dec))
                                }
                                Some(Err(ApiError::Forbidden { message, .. })) => {
                                    snapshot_item(item, DefinitionStatus::Denied(message), None)
                                }
                                Some(Err(ApiError::Unsupported { .. })) => {
                                    snapshot_item(item, DefinitionStatus::NotSupported, None)
                                }
                                Some(Err(e)) => snapshot_item(
                                    item,
                                    DefinitionStatus::Failed(api_error_line(&e)),
                                    None,
                                ),
                                None => snapshot_item(item, DefinitionStatus::NotRequested, None),
                            })
                            .collect();
                        let now = Utc::now();
                        build_snapshot(
                            now.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                            now,
                            ws,
                            name,
                            out,
                            true,
                            Vec::new(),
                            FactSource::FabricRest,
                        )
                    };
                    let s = snap(&source_items, &source_ws, &source_name);
                    let t = snap(&target_items, &target_ws, &target_name);
                    Ok((s, t))
                },
                move |this, result, _cx| match result {
                    Ok(Ok((s, t))) => {
                        this.state.envs.capture = Load::NotLoaded;
                        this.state.envs.captured = Some(CapturedStages {
                            pipeline_id,
                            source_stage_id: source.id.clone(),
                            target_stage_id: target.id.clone(),
                            source: s,
                            target: t,
                        });
                        this.state.recompute_stage_comparison();
                    }
                    Ok(Err(e)) => this.state.envs.capture = Load::Failed(Failure::Api(e)),
                    Err(f) => this.state.envs.capture = Load::Failed(f),
                },
            );
        }
    }

    fn read_operation_items(&mut self, op_id: String, cx: &mut Context<Self>) {
        if !matches!(self.state.mode, Mode::Live { .. })
            || self
                .state
                .envs
                .op_details
                .get(&op_id)
                .is_some_and(|l| l.is_loading())
        {
            return;
        }
        let Some(pipeline_id) = self.state.envs.selected.clone() else {
            return;
        };
        #[cfg(not(target_arch = "wasm32"))]
        {
            self.state
                .envs
                .op_details
                .insert(op_id.clone(), Load::Loading);
            cx.notify();
            let id = op_id.clone();
            self.with_token(
                super::Op::Plain,
                cx,
                async move |live, _progress| {
                    let client = live.client();
                    client.get_pipeline_operation(&pipeline_id, &id).await
                },
                move |this, result, _cx| {
                    let load = match result {
                        Ok(Ok(op)) => Load::Ready(op),
                        Ok(Err(e)) => Load::Failed(Failure::Api(e)),
                        Err(f) => Load::Failed(f),
                    };
                    this.state.envs.op_details.insert(op_id, load);
                },
            );
        }
        #[cfg(target_arch = "wasm32")]
        let _ = (cx, pipeline_id);
    }

    fn copy_stage_markdown(&mut self, cx: &mut Context<Self>) {
        let env = &self.state.envs;
        let (Some(inv), Some(id), Some(stages), Some(cmp)) = (
            env.pipelines.ready(),
            env.selected.as_ref(),
            env.stages(),
            env.comparison.as_ref(),
        ) else {
            return;
        };
        let (Some(p), Some(source), Some(target)) = (
            inv.pipelines.iter().find(|p| &p.pipeline.id == id),
            stages.get(env.source),
            stages.get(env.target),
        ) else {
            return;
        };
        let md = comparison_markdown(&p.pipeline, source, target, cmp);
        self.copy(md, "fabric_studio.environments.markdown_copied", cx);
    }

    pub(super) fn build_preflight_report(
        &self,
    ) -> Option<sqlly_fabric::preflight::PreflightReport> {
        let inv = self.state.inventory.ready()?;
        let env = &self.state.envs;
        let dep_inv = env.pipelines.ready()?;
        let id = env.selected.as_ref()?;
        let stages = env.stages()?;
        let p = dep_inv.pipelines.iter().find(|p| &p.pipeline.id == id)?;
        let source = stages.get(env.source)?;
        let target = stages.get(env.target)?;
        let assignments = stage_assignments(dep_inv);
        let ws_envs = sqlly_fabric::cross_env::workspace_envs(&inv.workspaces, &assignments);
        let index = sqlly_fabric::cross_env::EnvIndex::new(&inv.items, &inv.workspaces, &ws_envs);
        let defs: Vec<(ResourceKey, &DecodedDefinition)> = self
            .state
            .definitions
            .iter()
            .filter_map(|(k, l)| l.ready().map(|d| (k.clone(), d.as_ref())))
            .collect();
        let findings = index.scan_definitions(&defs);
        Some(sqlly_fabric::preflight::run_preflight(
            sqlly_fabric::preflight::PreflightInput {
                inventory: inv,
                pipeline: &p.pipeline,
                from_stage: source,
                to_stage: target,
                comparison: env.comparison.as_ref(),
                cross_env_findings: &findings,
                source_git_status: None,
                target_git_status: None,
                target_drift_reports: &[],
                shortcuts: &[],
            },
        ))
    }

    // ---- shared pieces used by other sections -----------------------------

    /// Inspector row naming the workspace's pipeline stage, when it has one.
    pub(super) fn render_stage_fact(
        &self,
        item: &Item,
        stacked: bool,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let a = self
            .state
            .envs
            .assignments
            .get(&item.key.workspace_id.to_ascii_lowercase())?;
        Some(self.fact_row_layout(
            t("fabric_studio.environments.inspector_stage"),
            tf(
                "fabric_studio.environments.inspector_stage_value",
                &[
                    ("stage", a.stage_name.as_str()),
                    ("pipeline", a.pipeline_name.as_str()),
                ],
            ),
            false,
            None,
            stacked,
            cx,
        ))
    }

    fn item_label(&self, key: &ResourceKey, snapshots: &[&Snapshot]) -> String {
        let inv = self.state.inventory.ready();
        let name = inv
            .and_then(|i| i.item(key))
            .map(|i| i.display_name.clone())
            .or_else(|| {
                snapshots
                    .iter()
                    .flat_map(|s| &s.items)
                    .find(|i| &i.key == key)
                    .map(|i| i.display_name.clone())
            })
            .unwrap_or_else(|| key.item_id.clone());
        let env = inv
            .and_then(|i| i.workspace(&key.workspace_id))
            .and_then(|w| w.environment);
        match env {
            Some(l) => tf(
                "fabric_studio.environments.owner_with_env",
                &[
                    ("item", name.as_str()),
                    ("env", env_label(l.environment).as_str()),
                ],
            ),
            None => name,
        }
    }

    /// Findings as a titled list; `None` when there are none.
    pub(super) fn render_env_findings(
        &self,
        title: String,
        findings: &[EnvFinding],
        snapshots: &[&Snapshot],
    ) -> Option<Div> {
        if findings.is_empty() {
            return None;
        }
        let inv = self.state.inventory.ready();
        let mut list = div()
            .flex()
            .flex_col()
            .gap(s(6.0))
            .min_w_0()
            .child(div().font_weight(FontWeight::SEMIBOLD).child(title));
        for f in findings {
            let owner = self.item_label(&f.owner, snapshots);
            let (mark, sentence) = match &f.kind {
                FindingKind::CrossEnvironment { target } => {
                    let target_name = inv
                        .and_then(|i| i.item(target))
                        .map(|i| i.display_name.clone())
                        .unwrap_or_else(|| target.item_id.clone());
                    let ws = inv
                        .and_then(|i| i.workspace(&target.workspace_id))
                        .map(workspace_title)
                        .unwrap_or_else(|| target.workspace_id.clone());
                    (
                        glyph(IconName::TriangleAlert, Theme::warning()),
                        tf(
                            "fabric_studio.environments.finding_cross",
                            &[
                                ("owner", owner.as_str()),
                                ("target", target_name.as_str()),
                                ("workspace", ws.as_str()),
                            ],
                        ),
                    )
                }
                FindingKind::UnknownId => (
                    glyph(IconName::Info, Theme::text_dim()),
                    tf(
                        "fabric_studio.environments.finding_unknown",
                        &[("owner", owner.as_str()), ("id", f.id.as_str())],
                    ),
                ),
            };
            let location = match &f.location {
                FindingLocation::JsonPointer(p) => p.clone(),
                FindingLocation::Line(n) => tf(
                    "fabric_studio.environments.finding_line",
                    &[("line", n.to_string().as_str())],
                ),
            };
            list = list.child(
                div()
                    .flex()
                    .flex_row()
                    .gap(s(6.0))
                    .items_start()
                    .min_w_0()
                    .child(div().flex_none().pt(s(3.0)).child(mark))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .min_w_0()
                            .child(div().whitespace_normal().child(sentence))
                            .child(
                                div()
                                    .whitespace_normal()
                                    .font_family(mono())
                                    .text_color(Theme::text_dim())
                                    .child(format!("{} \u{00b7} {location}", f.part_path)),
                            ),
                    ),
            );
        }
        Some(list)
    }

    // ---- section -----------------------------------------------------------

    pub(super) fn render_environments(&self, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.state.mode, Mode::Idle) {
            return self.render_not_loaded(cx);
        }
        let live = matches!(self.state.mode, Mode::Live { .. });
        let env = &self.state.envs;
        let loading = env.pipelines.is_loading();
        let label = if loading {
            t("fabric_studio.environments.loading_pipelines")
        } else if env.pipelines.ready().is_some() {
            t("fabric_studio.environments.reload_button")
        } else {
            t("fabric_studio.environments.load_button")
        };
        let load = div()
            .flex_none()
            .flex()
            .flex_row()
            .items_center()
            .gap(s(8.0))
            .child(primary_button(
                Button::new("fabric-env-load")
                    .small()
                    .label(label)
                    .tooltip(t("fabric_studio.environments.load_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.load_pipelines(cx))),
                !live || loading,
            ))
            .when(!live, |d| {
                d.child(disabled_reason(t(
                    "fabric_studio.environments.load_needs_live",
                )))
            });
        let header = self
            .section_header(Section::Environments, cx)
            .child(div().flex_1())
            .child(load);

        let signature = (
            self.generation,
            env.selected.clone(),
            env.source,
            env.target,
        );
        let entries = self.env_list.sync(signature, env_entries(env));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            // The page under the header is one virtual list: a pipeline
            // with thousands of items or a long deployment history builds
            // only the rows in view.
            .child(
                div().id("fabric-env-body").flex_1().min_h_0().child(
                    gpui::list(
                        self.env_list.state(),
                        cx.processor(move |this, ix: usize, _window, cx| match entries.get(ix) {
                            Some(entry) => this.render_env_entry(*entry, cx),
                            None => div().into_any_element(),
                        }),
                    )
                    .size_full(),
                ),
            )
            .into_any_element()
    }

    /// One entry of the Environments page. Rows sit inside the page's side
    /// padding and width limit, 8 px apart as in one column.
    fn render_env_entry(&self, entry: EnvEntry, cx: &mut Context<Self>) -> AnyElement {
        let env = &self.state.envs;
        let (top, block) = match entry {
            EnvEntry::Top => return self.render_env_top(cx),
            EnvEntry::Foot => return div().h(s(16.0)).into_any_element(),
            EnvEntry::StageRow(ix, _) => (
                8.0,
                env.comparison
                    .as_ref()
                    .and_then(|cmp| cmp.rows.get(ix))
                    .map(|row| self.render_stage_row(ix, row, cx).into_any_element()),
            ),
            // The gap between the page's blocks, then the block's own.
            EnvEntry::HistoryHead => (
                14.0 + 8.0,
                env.detail().map(|detail| self.render_history_head(detail)),
            ),
            EnvEntry::Operation(ix, _) => (
                8.0,
                env.stages().zip(env.detail()).and_then(|(stages, detail)| {
                    let op = detail.operations.as_ref().ok()?.get(ix)?;
                    let stage_name = |id: &Option<String>| {
                        id.as_ref()
                            .and_then(|id| stages.iter().find(|s| &s.id == id))
                            .map(|s| s.display_name.clone())
                            .unwrap_or_else(|| t("fabric_studio.environments.stage_unknown"))
                    };
                    Some(
                        self.render_operation(ix, op, &stage_name, cx)
                            .into_any_element(),
                    )
                }),
            ),
        };
        div()
            .max_w(s(SECTION_MAX_WIDTH))
            .px(s(16.0))
            .pt(s(top))
            .children(block)
            .into_any_element()
    }

    /// The top of the page: the pipeline picker, the stages, the stage
    /// pickers and the head of the comparison (or why there is none).
    fn render_env_top(&self, cx: &mut Context<Self>) -> AnyElement {
        let env = &self.state.envs;
        let mut body = div()
            .flex()
            .flex_col()
            .max_w(s(SECTION_MAX_WIDTH))
            .px(s(16.0))
            .pt(s(16.0))
            .gap(s(14.0));
        match &env.pipelines {
            Load::NotLoaded => {
                body = body.child(self.render_pane_empty(
                    t("fabric_studio.environments.not_loaded_title"),
                    t("fabric_studio.environments.not_loaded_body"),
                ));
            }
            Load::Loading => {
                body = body.child(
                    div()
                        .text_color(Theme::text_dim())
                        .child(t("fabric_studio.environments.loading_pipelines")),
                );
            }
            Load::Failed(f) => {
                let (title, text) = failure_text(f);
                body = body.child(self.render_pane_empty(title, text));
            }
            Load::Ready(inv) if inv.pipelines.is_empty() => {
                body = body.child(self.render_pane_empty(
                    t("fabric_studio.environments.none_title"),
                    t("fabric_studio.environments.none_body"),
                ));
            }
            Load::Ready(inv) => {
                body = body.child(self.render_pipeline_picker(inv, cx));
                if !inv.complete {
                    body = body.child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.environments.partial_note")),
                    );
                }
                body = body.children(self.render_pipeline_body(inv, cx));
            }
        }
        body.into_any_element()
    }

    fn render_pipeline_picker(&self, inv: &DeploymentInventory, cx: &mut Context<Self>) -> Div {
        let selected = self.state.envs.selected.clone();
        let mut row = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(6.0))
            .child(
                div()
                    .mr(s(4.0))
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.environments.pipeline_label")),
            );
        for (ix, p) in inv.pipelines.iter().enumerate() {
            let id = p.pipeline.id.clone();
            let active = selected.as_ref() == Some(&id);
            row = row.child(
                Button::new(("fabric-env-pipeline", ix))
                    .small()
                    .ghost()
                    .selected(active)
                    .label(p.pipeline.display_name.clone())
                    .when_some(p.pipeline.description.clone(), |b, d| b.tooltip(d))
                    .on_click(
                        cx.listener(move |this, _, _, cx| this.pick_pipeline(id.clone(), cx)),
                    ),
            );
        }
        row
    }

    fn render_pipeline_body(
        &self,
        inv: &DeploymentInventory,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let env = &self.state.envs;
        let Some(summary) = env
            .selected
            .as_ref()
            .and_then(|id| inv.pipelines.iter().find(|p| &p.pipeline.id == id))
        else {
            return Vec::new();
        };
        let stages = match &summary.stages {
            Ok(stages) => stages,
            Err(e) => {
                let msg = api_error_line(e);
                return vec![
                    div()
                        .whitespace_normal()
                        .text_color(Theme::text_dim())
                        .child(tf(
                            "fabric_studio.environments.stages_failed",
                            &[("message", msg.as_str())],
                        ))
                        .into_any_element(),
                ];
            }
        };
        let mut out = vec![self.render_stage_strip(stages, cx).into_any_element()];
        match env.details.get(&summary.pipeline.id) {
            Some(Load::Ready(detail)) => {
                out.push(self.render_stage_pickers(stages, cx).into_any_element());
                // Its rows, and the deployment history, are entries of
                // the page's list (see `env_entries`).
                out.push(self.render_comparison(stages, detail, cx));
            }
            Some(Load::Failed(f)) => {
                let (title, text) = failure_text(f);
                out.push(self.render_pane_empty(title, text));
            }
            Some(Load::Loading) => out.push(
                div()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.environments.detail_loading"))
                    .into_any_element(),
            ),
            Some(Load::NotLoaded) | None => {}
        }
        out
    }

    fn render_stage_strip(&self, stages: &[PipelineStage], _cx: &mut Context<Self>) -> Div {
        let detail = self.state.envs.detail();
        let mut strip = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_start()
            .gap(s(8.0));
        for (ix, stage) in stages.iter().enumerate() {
            if ix > 0 {
                strip = strip.child(
                    div()
                        .pt(s(2.0))
                        .text_color(Theme::text_dim())
                        .child("\u{2192}"),
                );
            }
            let ws_line = match (&stage.workspace_id, &stage.workspace_name) {
                (None, _) => t("fabric_studio.environments.stage_no_workspace"),
                (Some(_), Some(name)) => name.clone(),
                (Some(id), None) => self
                    .state
                    .inventory
                    .ready()
                    .and_then(|i| i.workspace(id))
                    .map(|w| w.display_name.clone())
                    .unwrap_or_else(|| t("fabric_studio.environments.stage_workspace_hidden")),
            };
            let items_line = detail
                .and_then(|d| d.stage_items.iter().find(|si| si.stage_id == stage.id))
                .map(|si| match &si.items {
                    Ok(l) => tf(
                        "fabric_studio.environments.stage_items_count",
                        &[("count", l.items.len().to_string().as_str())],
                    ),
                    Err(e) => tf(
                        "fabric_studio.environments.stage_items_failed",
                        &[("message", api_error_line(e).as_str())],
                    ),
                });
            strip = strip.child(
                div()
                    .flex()
                    .flex_col()
                    .min_w(s(140.0))
                    .max_w(s(260.0))
                    .px(s(10.0))
                    .py(s(6.0))
                    .border_1()
                    .border_color(Theme::border())
                    .rounded(s(4.0))
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(stage.display_name.clone()),
                    )
                    .child(
                        div()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .text_color(Theme::text_dim())
                            .child(ws_line),
                    )
                    .when_some(items_line, |d, l| {
                        d.child(div().text_color(Theme::text_dim()).child(l))
                    }),
            );
        }
        strip
    }

    fn render_stage_pickers(&self, stages: &[PipelineStage], cx: &mut Context<Self>) -> Div {
        let env = &self.state.envs;
        let picker = |target: bool, cx: &mut Context<Self>| {
            let current = if target { env.target } else { env.source };
            let mut track = div().flex().flex_row().flex_wrap().gap(s(4.0));
            for (ix, stage) in stages.iter().enumerate() {
                let disabled = stage.workspace_id.is_none();
                track = track.child(
                    Button::new(if target {
                        ("fabric-env-target", ix)
                    } else {
                        ("fabric-env-source", ix)
                    })
                    .small()
                    .ghost()
                    .selected(ix == current)
                    .disabled(disabled)
                    .label(stage.display_name.clone())
                    .when(disabled, |b| {
                        b.tooltip(t("fabric_studio.environments.stage_no_workspace"))
                    })
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_stage(target, ix, cx))),
                );
            }
            track
        };
        let source = picker(false, cx);
        let target = picker(true, cx);
        div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(12.0))
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.environments.source_label")),
                    )
                    .child(source),
            )
            .child(
                div()
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(s(6.0))
                    .child(
                        div()
                            .text_color(Theme::text_dim())
                            .child(t("fabric_studio.environments.target_label")),
                    )
                    .child(target),
            )
    }

    fn render_comparison(
        &self,
        stages: &[PipelineStage],
        detail: &PipelineDetail,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let env = &self.state.envs;
        if env.source == env.target {
            return div()
                .text_color(Theme::text_dim())
                .child(t("fabric_studio.environments.same_stage_note"))
                .into_any_element();
        }
        if let Err(stage) = EnvState::stage_lists(stages, detail) {
            let msg = detail
                .stage_items
                .iter()
                .find(|si| si.stage_id == stage.id)
                .and_then(|si| si.items.as_ref().err())
                .map(api_error_line)
                .unwrap_or_default();
            return div()
                .whitespace_normal()
                .text_color(Theme::text_dim())
                .child(tf(
                    "fabric_studio.environments.stage_items_failed",
                    &[("message", msg.as_str())],
                ))
                .into_any_element();
        }
        let Some(cmp) = env.comparison.as_ref() else {
            return div().into_any_element();
        };
        let capturing = env.capture.is_loading();
        let compare_label = match (capturing, env.progress) {
            (true, Some((done, total))) => tf(
                "fabric_studio.environments.comparing_progress",
                &[
                    ("done", done.to_string().as_str()),
                    ("total", total.to_string().as_str()),
                ],
            ),
            (true, None) => t("fabric_studio.environments.comparing"),
            (false, _) => t("fabric_studio.environments.compare_definitions"),
        };
        let toolbar = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(8.0))
            .child(primary_button(
                Button::new("fabric-env-compare")
                    .small()
                    .label(compare_label)
                    .tooltip(t("fabric_studio.environments.compare_tooltip"))
                    .on_click(cx.listener(|this, _, _, cx| this.compare_stage_definitions(cx))),
                capturing,
            ))
            .child(
                Button::new("fabric-env-copy-csv")
                    .small()
                    .outline()
                    .label(t("fabric_studio.environments.copy_csv"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let env = &this.state.envs;
                        if let (Some(inv), Some(id), Some(stages), Some(cmp)) = (
                            env.pipelines.ready(),
                            env.selected.as_ref(),
                            env.stages(),
                            env.comparison.as_ref(),
                        ) && let (Some(p), Some(source), Some(target)) = (
                            inv.pipelines.iter().find(|p| &p.pipeline.id == id),
                            stages.get(env.source),
                            stages.get(env.target),
                        ) {
                            let csv = sqlly_fabric::surface_export::comparison_to_csv(
                                cmp,
                                &p.pipeline.display_name,
                                &source.display_name,
                                &target.display_name,
                            );
                            this.copy(csv, "fabric_studio.notices.copied", cx);
                        }
                    })),
            )
            .child(
                Button::new("fabric-env-copy-md")
                    .small()
                    .outline()
                    .label(t("fabric_studio.environments.copy_markdown"))
                    .on_click(cx.listener(|this, _, _, cx| this.copy_stage_markdown(cx))),
            )
            .child(
                Button::new("fabric-env-copy-json")
                    .small()
                    .outline()
                    .label(t("fabric_studio.environments.copy_json"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        let env = &this.state.envs;
                        if let (Some(inv), Some(id), Some(stages), Some(cmp)) = (
                            env.pipelines.ready(),
                            env.selected.as_ref(),
                            env.stages(),
                            env.comparison.as_ref(),
                        ) && let (Some(p), Some(source), Some(target)) = (
                            inv.pipelines.iter().find(|p| &p.pipeline.id == id),
                            stages.get(env.source),
                            stages.get(env.target),
                        ) {
                            let json = sqlly_fabric::surface_export::comparison_to_json(
                                cmp,
                                &p.pipeline.display_name,
                                &source.display_name,
                                &target.display_name,
                            );
                            this.copy(json, "fabric_studio.notices.copied", cx);
                        }
                    })),
            )
            .child(
                Button::new("fabric-env-preflight-md")
                    .small()
                    .outline()
                    .label(t("fabric_studio.environments.copy_preflight_md"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(report) = this.build_preflight_report() {
                            this.copy(
                                sqlly_fabric::preflight::preflight_to_markdown(&report),
                                "fabric_studio.notices.copied",
                                cx,
                            );
                        }
                    })),
            )
            .child(
                Button::new("fabric-env-preflight-json")
                    .small()
                    .outline()
                    .label(t("fabric_studio.environments.copy_preflight_json"))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(report) = this.build_preflight_report()
                            && let Ok(json) = sqlly_fabric::preflight::preflight_to_json(&report)
                        {
                            this.copy(json, "fabric_studio.notices.copied", cx);
                        }
                    })),
            );
        let mut counts = div().flex().flex_row().flex_wrap().gap(s(14.0));
        for status in STAGE_STATUS_ORDER {
            let n = cmp.count(status);
            counts = counts.child(
                div()
                    .id(("fabric-env-count", status as usize))
                    .flex()
                    .flex_row()
                    .gap(s(4.0))
                    .text_color(if n > 0 {
                        Theme::text()
                    } else {
                        Theme::text_dim()
                    })
                    .child(t(status_key(status)))
                    .child(div().font_family(mono()).child(n.to_string()))
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(t(status_tooltip_key(status)))
                            .build(window, cx)
                    }),
            );
        }
        let note = |text: String| {
            div()
                .whitespace_normal()
                .text_color(Theme::text_dim())
                .child(text)
        };
        let mut col = div()
            .flex()
            .flex_col()
            .gap(s(8.0))
            .child(toolbar)
            .child(counts);
        if let Load::Failed(f) = &env.capture {
            col = col.child(note(failure_line(f)));
        }
        if cmp.pairing_not_reported {
            col = col.child(note(t(
                "fabric_studio.environments.pairing_not_reported_note",
            )));
        }
        col = col.child(note(t(if cmp.definitions_compared {
            "fabric_studio.environments.definitions_compared_note"
        } else {
            "fabric_studio.environments.definitions_not_compared"
        })));
        let snaps: Vec<&Snapshot> = env
            .captured
            .iter()
            .flat_map(|c| [&c.source, &c.target])
            .collect();
        col = col.children(self.render_env_findings(
            t("fabric_studio.environments.findings_title"),
            &env.comparison_findings,
            &snaps,
        ));
        if cmp.rows.is_empty() {
            col = col.child(note(t("fabric_studio.environments.no_rows")));
        }
        col.into_any_element()
    }

    fn render_stage_row(
        &self,
        ix: usize,
        row: &sqlly_fabric::deployment::StageRow,
        cx: &mut Context<Self>,
    ) -> Div {
        let expanded = self.state.envs.expanded_rows.contains(&ix);
        let expandable = !row.parts.is_empty();
        let status_color = match row.status {
            StageStatus::Different | StageStatus::NotDeployed | StageStatus::OnlyInTarget => {
                Theme::text()
            }
            _ => Theme::text_dim(),
        };
        let basis = row.basis.map(|b| match b {
            PairBasis::DeploymentPipeline => t("fabric_studio.environments.paired_by_pipeline"),
            PairBasis::NameGuess => t("fabric_studio.environments.name_guess"),
        });
        let deployed = row
            .target
            .as_ref()
            .and_then(|t| t.last_deployment_time)
            .map(|time| {
                tf(
                    "fabric_studio.environments.last_deployed",
                    &[("time", utc(time).as_str())],
                )
            });
        let line = div()
            .id(("fabric-env-row", ix))
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(10.0))
            .min_h(px(Theme::row_height()))
            .px(s(6.0))
            .rounded(s(4.0))
            .when(expandable, |d| {
                d.cursor_pointer()
                    .hover(|st| st.bg(Theme::row_hover()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let rows = &mut this.state.envs.expanded_rows;
                        if !rows.remove(&ix) {
                            rows.insert(ix);
                        }
                        cx.notify();
                    }))
            })
            .child(
                div()
                    .w(s(110.0))
                    .flex_none()
                    .text_color(status_color)
                    .child(t(status_key(row.status))),
            )
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(row.name().to_string()),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(Theme::text_dim())
                    .child(item_type_label(&row.item_type)),
            )
            .when_some(basis, |d, b| {
                d.child(div().flex_none().text_color(Theme::text_dim()).child(b))
            })
            .when_some(deployed, |d, text| {
                d.child(div().flex_none().text_color(Theme::text_dim()).child(text))
            });
        let mut block = div().flex().flex_col().child(line);
        if expanded {
            let indent = s(16.0);
            for (pix, part) in row.parts.iter().enumerate() {
                block = block.child(self.render_part_change(
                    STAGE_FOLD_BASE + ix,
                    pix,
                    part,
                    indent,
                    cx,
                ));
            }
        }
        block
    }

    /// The head of the deployment history: its title, then why there is
    /// nothing under it, or the note about what Fabric keeps.
    fn render_history_head(&self, detail: &PipelineDetail) -> AnyElement {
        let title = div()
            .font_weight(FontWeight::SEMIBOLD)
            .child(t("fabric_studio.environments.history_title"));
        let mut col = div().flex().flex_col().gap(s(8.0)).child(title);
        let ops = match &detail.operations {
            Ok(ops) => ops,
            Err(e) => {
                return col
                    .child(
                        div()
                            .whitespace_normal()
                            .text_color(Theme::text_dim())
                            .child(tf(
                                "fabric_studio.environments.history_failed",
                                &[("message", api_error_line(e).as_str())],
                            )),
                    )
                    .into_any_element();
            }
        };
        col = col.child(
            div()
                .text_color(Theme::text_dim())
                .child(t("fabric_studio.environments.history_note")),
        );
        if ops.is_empty() {
            col = col.child(
                div()
                    .text_color(Theme::text_dim())
                    .child(t("fabric_studio.environments.history_empty")),
            );
        }
        col.into_any_element()
    }

    fn render_operation(
        &self,
        ix: usize,
        op: &DeploymentOperation,
        stage_name: &dyn Fn(&Option<String>) -> String,
        cx: &mut Context<Self>,
    ) -> Div {
        let env = &self.state.envs;
        let expanded = env.expanded_ops.contains(&op.id);
        let route = tf(
            "fabric_studio.environments.op_route",
            &[
                ("source", stage_name(&op.source_stage_id).as_str()),
                ("target", stage_name(&op.target_stage_id).as_str()),
            ],
        );
        let when = op
            .when()
            .map(utc)
            .unwrap_or_else(|| t("fabric_studio.environments.time_unknown"));
        let who = op
            .performed_by
            .as_ref()
            .and_then(|p| p.label())
            .map(|w| tf("fabric_studio.environments.op_by", &[("who", w)]))
            .unwrap_or_else(|| t("fabric_studio.environments.op_by_unknown"));
        let counts = op.counts.as_ref().map(|c| {
            tf(
                "fabric_studio.environments.op_counts",
                &[
                    ("new", count_text(c.new_items).as_str()),
                    ("different", count_text(c.different_items).as_str()),
                    ("unchanged", count_text(c.unchanged_items).as_str()),
                ],
            )
        });
        let op_id = op.id.clone();
        let head = div()
            .flex()
            .flex_row()
            .flex_wrap()
            .items_center()
            .gap(s(10.0))
            .child(op_glyph(&op.status))
            .child(div().flex_none().child(op_status_text(&op.status)))
            .child(div().flex_none().child(route))
            .child(
                div()
                    .flex_none()
                    .font_family(mono())
                    .text_color(Theme::text_dim())
                    .child(when),
            )
            .child(div().flex_none().text_color(Theme::text_dim()).child(who))
            .when_some(counts, |d, c| {
                d.child(div().flex_none().text_color(Theme::text_dim()).child(c))
            })
            .child(
                Button::new(("fabric-env-op-toggle", ix))
                    .xsmall()
                    .ghost()
                    .label(t(if expanded {
                        "fabric_studio.environments.op_hide_items"
                    } else {
                        "fabric_studio.environments.op_show_items"
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let ops = &mut this.state.envs.expanded_ops;
                        if !ops.remove(&op_id) {
                            ops.insert(op_id.clone());
                        }
                        cx.notify();
                    })),
            );
        let mut block = div()
            .flex()
            .flex_col()
            .gap(s(4.0))
            .px(s(6.0))
            .py(s(4.0))
            .border_b_1()
            .border_color(Theme::border())
            .child(head);
        if let Some(note) = &op.note {
            let text = if op.note_truncated {
                tf(
                    "fabric_studio.environments.op_note_truncated",
                    &[("note", note.as_str())],
                )
            } else {
                note.clone()
            };
            block = block.child(
                div()
                    .pl(s(22.0))
                    .whitespace_normal()
                    .text_color(Theme::text_dim())
                    .child(tf("fabric_studio.environments.op_note", &[("note", &text)])),
            );
        }
        if expanded {
            block = block.child(self.render_operation_items(ix, op, cx));
        }
        block
    }

    fn render_operation_items(
        &self,
        ix: usize,
        op: &DeploymentOperation,
        cx: &mut Context<Self>,
    ) -> Div {
        let env = &self.state.envs;
        let detail = env.op_details.get(&op.id);
        let steps = op.steps.as_ref().or_else(|| {
            detail
                .and_then(|d| d.ready())
                .and_then(|o| o.steps.as_ref())
        });
        let mut col = div().flex().flex_col().gap(s(2.0)).pl(s(22.0));
        let dim = |text: String| div().text_color(Theme::text_dim()).child(text);
        match (steps, detail) {
            (Some(steps), _) if steps.is_empty() => {
                col = col.child(dim(t("fabric_studio.environments.op_no_steps")));
            }
            (Some(steps), _) => {
                for step in steps {
                    let name = step
                        .source_name
                        .clone()
                        .or_else(|| step.source_item_id.clone())
                        .unwrap_or_default();
                    col = col.child(
                        div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .flex()
                                    .flex_row()
                                    .flex_wrap()
                                    .gap(s(10.0))
                                    .child(op_glyph(&step.status))
                                    .child(div().child(name))
                                    .when_some(step.item_type.as_ref(), |d, ty| {
                                        d.child(
                                            div()
                                                .text_color(Theme::text_dim())
                                                .child(item_type_label(ty)),
                                        )
                                    })
                                    .when_some(step.pre_state.as_ref(), |d, p| {
                                        d.child(
                                            div()
                                                .text_color(Theme::text_dim())
                                                .child(pre_state_text(p)),
                                        )
                                    })
                                    .when_some(step.target_name.clone(), |d, target| {
                                        d.child(dim(tf(
                                            "fabric_studio.environments.step_replaced",
                                            &[("target", target.as_str())],
                                        )))
                                    }),
                            )
                            .when_some(step.error.clone(), |d, e| {
                                d.child(
                                    div()
                                        .pl(s(22.0))
                                        .whitespace_normal()
                                        .text_color(Theme::error())
                                        .child(e),
                                )
                            }),
                    );
                }
            }
            (None, Some(Load::Loading)) => {
                col = col.child(dim(t("fabric_studio.environments.op_reading_items")));
            }
            (None, Some(Load::Failed(f))) => {
                let (_, text) = failure_text(f);
                col = col.child(dim(tf(
                    "fabric_studio.environments.op_items_failed",
                    &[("message", text.as_str())],
                )));
            }
            (None, _) => {
                let live = matches!(self.state.mode, Mode::Live { .. });
                let op_id = op.id.clone();
                col = col.child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(s(8.0))
                        .child(
                            Button::new(("fabric-env-op-read", ix))
                                .xsmall()
                                .outline()
                                .disabled(!live)
                                .label(t("fabric_studio.environments.op_read_items"))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.read_operation_items(op_id.clone(), cx)
                                })),
                        )
                        .when(!live, |d| {
                            d.child(disabled_reason(t(
                                "fabric_studio.environments.op_items_sample",
                            )))
                        }),
                );
            }
        }
        col
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fabric_studio::state::StudioState;

    fn now() -> chrono::DateTime<Utc> {
        chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 12, 10, 12, 0, 0).unwrap()
    }

    #[test]
    fn sample_labels_workspaces_from_their_pipeline_stage() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let inv = st.inventory.ready().unwrap();
        let stage_labeled = inv
            .workspaces
            .iter()
            .filter(|w| {
                w.environment
                    .is_some_and(|l| l.source == sqlly_fabric::LabelSource::DeploymentStage)
            })
            .count();
        assert_eq!(stage_labeled, 3);
        assert_eq!(st.envs.assignments.len(), 3);
    }

    #[test]
    fn sample_compares_first_and_last_stage_and_finds_the_dev_reference() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let cmp = st.envs.comparison.as_ref().unwrap();
        assert!(!cmp.definitions_compared);
        assert!(cmp.count(StageStatus::OnlyInTarget) >= 1);
        assert!(cmp.count(StageStatus::NotDeployed) >= 1);
        st.capture_sample_stages();
        let cmp = st.envs.comparison.as_ref().unwrap();
        assert!(cmp.definitions_compared);
        assert!(cmp.count(StageStatus::Different) >= 1);
        assert!(
            st.envs
                .comparison_findings
                .iter()
                .any(|f| matches!(f.kind, FindingKind::CrossEnvironment { .. }))
        );
        assert!(
            st.envs
                .comparison_findings
                .iter()
                .any(|f| f.kind == FindingKind::UnknownId)
        );
    }

    #[test]
    fn changing_a_stage_drops_definitions_read_for_the_old_pair() {
        let mut st = StudioState::new();
        st.load_sample(now());
        st.capture_sample_stages();
        assert!(st.envs.captured.is_some());
        st.envs.set_source(1);
        assert!(st.envs.captured.is_none());
        st.recompute_stage_comparison();
        assert!(!st.envs.comparison.as_ref().unwrap().definitions_compared);
        // Picking the target's stage as source swaps them.
        st.envs.set_source(2);
        assert_eq!((st.envs.source, st.envs.target), (2, 1));
    }

    #[test]
    fn reloading_pipelines_forgets_stage_items_and_history_read_before() {
        let mut st = StudioState::new();
        st.load_sample(now());
        assert!(!st.envs.details.is_empty());
        st.envs
            .op_details
            .insert("op".into(), Load::Failed(Failure::SignInRequired));
        let inv = st.envs.pipelines.ready().unwrap().clone();
        st.set_pipelines(inv);
        assert!(st.envs.details.is_empty(), "details are read again");
        assert!(st.envs.op_details.is_empty());
    }

    #[test]
    fn a_pipeline_detail_is_stored_under_the_pipeline_it_was_read_for() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let selected = st.envs.selected.clone().unwrap();
        let before = st.envs.details.get(&selected).cloned();
        // The answer for another pipeline arrives while this one is selected.
        st.set_pipeline_detail("other".into(), Load::Failed(Failure::SignInRequired));
        assert!(matches!(
            st.envs.details.get("other"),
            Some(Load::Failed(_))
        ));
        assert_eq!(
            st.envs.details.get(&selected).map(Load::is_loading),
            before.as_ref().map(Load::is_loading)
        );
        assert!(st.envs.details.get(&selected).unwrap().ready().is_some());
    }

    #[test]
    fn the_page_lists_one_entry_per_comparison_row_and_deployment() {
        let mut st = StudioState::new();
        assert_eq!(
            env_entries(&st.envs),
            [EnvEntry::Top, EnvEntry::Foot],
            "nothing loaded: only the page's own content"
        );
        st.load_sample(now());
        let rows = st.envs.comparison.as_ref().expect("comparison").rows.len();
        let ops = st
            .envs
            .detail()
            .and_then(|d| d.operations.as_ref().ok())
            .expect("history")
            .len();
        assert!(rows > 0 && ops > 0);
        let entries = env_entries(&st.envs);
        assert_eq!(entries.len(), 1 + rows + 1 + ops + 1);
        assert_eq!(entries[1], EnvEntry::StageRow(0, false));
        assert_eq!(entries[1 + rows], EnvEntry::HistoryHead);
        assert_eq!(entries[1 + rows + ops], EnvEntry::Operation(ops - 1, false));
        assert_eq!(entries.last(), Some(&EnvEntry::Foot));

        // The same stage twice has nothing to compare; the history stays.
        st.envs.target = st.envs.source;
        let entries = env_entries(&st.envs);
        assert!(!entries.contains(&EnvEntry::StageRow(0, false)));
        assert_eq!(entries.len(), 1 + 1 + ops + 1);
    }

    #[test]
    fn dev_and_prod_snapshots_pair_through_the_pipeline() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let prod = st
            .snapshots
            .iter()
            .position(|s| s.label == SAMPLE_PROD_LABEL)
            .expect("sample lists a Prod snapshot");
        st.set_after(prod);
        let d = st.diff.as_ref().unwrap();
        assert!(!d.same_workspace);
        assert!(
            d.items
                .iter()
                .any(|i| i.basis == sqlly_fabric::snapshot::MatchBasis::DeploymentPipeline)
        );
        assert!(
            st.envs
                .snapshot_findings
                .iter()
                .any(|f| matches!(f.kind, FindingKind::CrossEnvironment { .. }))
        );
    }

    #[test]
    fn inspector_findings_come_from_the_loaded_definition() {
        let mut st = StudioState::new();
        st.load_sample(now());
        let inv = st.inventory.ready().unwrap();
        let prod_load = inv
            .items
            .iter()
            .find(|i| {
                i.display_name == "GoldLoad"
                    && inv.workspace(&i.key.workspace_id).is_some_and(|w| {
                        w.environment
                            .is_some_and(|l| l.environment == sqlly_fabric::Environment::Prod)
                    })
            })
            .unwrap()
            .key
            .clone();
        assert_eq!(st.item_env_findings(&prod_load).len(), 2);
        let dev_load = inv
            .items
            .iter()
            .find(|i| i.display_name == "GoldLoad" && i.key != prod_load)
            .unwrap()
            .key
            .clone();
        assert!(st.item_env_findings(&dev_load).is_empty());
    }

    #[test]
    fn leaving_the_sample_settles_loads() {
        let mut env = EnvState {
            pipelines: Load::Loading,
            capture: Load::Loading,
            progress: Some((1, 2)),
            ..EnvState::default()
        };
        env.details.insert("p".into(), Load::Loading);
        env.settle();
        assert!(matches!(env.pipelines, Load::NotLoaded));
        assert!(env.details.is_empty());
        assert!(env.progress.is_none());
    }

    #[test]
    fn unknown_counts_are_not_zero() {
        assert_ne!(count_text(None), "0");
        assert_eq!(count_text(Some(0)), "0");
    }
}
