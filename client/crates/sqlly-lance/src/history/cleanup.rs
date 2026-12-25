//! Retained-version cleanup: dry-run plan first, explicit confirmation second (spec IDX).
//!
//! The plan comes from Lance's read-only cleanup explanation. Execution re-evaluates the
//! dataset, so the receipt reports what the engine actually removed. Tagged versions, the
//! current head, and versions other branches depend on stay protected by the engine; every
//! version cleanup does remove can no longer be checked out or restored.

use std::collections::BTreeMap;
use std::time::Duration;

use chrono::{DateTime, Utc};
use lance::dataset::cleanup::{
    CleanupExplanation, CleanupFileKind, CleanupPolicy, CleanupPolicyBuilder, RemovalStats,
};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::LanceAdapter;
use crate::error::{LanceError, Result};
use crate::hashing::DigestWriter;
use crate::model::CapabilityKind;
use crate::stream::cancellable;

pub const DEFAULT_CLEANUP_LISTED_FILES: usize = 200;
pub const MAX_CLEANUP_LISTED_FILES: usize = 10_000;
const MAX_PENDING_CLEANUP_PLANS: usize = 32;

/// Which retained versions a cleanup may consider. Lance still protects tags, the head, and
/// branch dependencies whatever this selects.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupRetention {
    /// Versions committed before `now - age`, with the cutoff fixed when the plan is made.
    OlderThan(Duration),
    /// Keep the newest `n` versions.
    KeepLatest(usize),
    /// Versions numbered below this one.
    BeforeVersion(u64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupRequest {
    pub table: String,
    pub retention: CleanupRetention,
    pub max_listed_files: usize,
}

impl CleanupRequest {
    pub fn new(table: impl Into<String>, retention: CleanupRetention) -> Self {
        Self {
            table: table.into(),
            retention,
            max_listed_files: DEFAULT_CLEANUP_LISTED_FILES,
        }
    }
}

/// The exact cutoffs handed to Lance, fixed when the plan is made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedCleanupPolicy {
    pub before_timestamp: Option<DateTime<Utc>>,
    pub before_version: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CleanupFile {
    Manifest,
    Data,
    Transaction,
    Index,
    Deletion,
    TemporaryManifest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupCandidate {
    pub path: String,
    pub kind: CleanupFile,
    pub size_bytes: u64,
    /// Removable only because it is old enough to be treated as an abandoned write.
    pub unverified: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtectedTag {
    pub name: String,
    pub version: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupBranchReference {
    pub branch: String,
    pub referenced_version: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupCounts {
    pub versions: u64,
    pub bytes: u64,
    pub data_files: u64,
    pub transaction_files: u64,
    pub index_files: u64,
    pub deletion_files: u64,
    pub failed_deletes: u64,
}

/// What cleanup always costs. There is no variant that claims history is fully kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryLossNotice {
    RemovedVersionsCannotBeCheckedOutOrRestored,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupPlan {
    pub plan_id: u64,
    pub operation_hash: String,
    pub table: String,
    pub observed_head_version: u64,
    pub retention: CleanupRetention,
    pub policy: ResolvedCleanupPolicy,
    /// Main-branch versions the policy selects, before engine protections. A preview only.
    pub versions_selected_by_policy: Vec<u64>,
    pub protected_tags: Vec<ProtectedTag>,
    pub branch_references: Vec<CleanupBranchReference>,
    /// The engine's dry-run totals.
    pub dry_run: CleanupCounts,
    pub candidates: Vec<CleanupCandidate>,
    pub candidates_truncated: bool,
    pub engine_warnings: Vec<String>,
    pub history_loss: HistoryLossNotice,
    pub created_at: DateTime<Utc>,
}

/// The user's explicit confirmation: the plan identity plus the table name typed back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupConfirmation {
    pub plan_id: u64,
    pub operation_hash: String,
    pub typed_table_name: String,
}

impl CleanupConfirmation {
    pub fn for_plan(plan: &CleanupPlan, typed_table_name: impl Into<String>) -> Self {
        Self {
            plan_id: plan.plan_id,
            operation_hash: plan.operation_hash.clone(),
            typed_table_name: typed_table_name.into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CleanupReceipt {
    pub table: String,
    pub head_version: u64,
    /// What the engine removed on execution, which can differ from the dry run.
    pub removed: CleanupCounts,
    pub planned: CleanupCounts,
    pub executed_at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub(crate) struct CleanupPlanRecord {
    table: String,
    operation_hash: String,
    observed_head_version: u64,
    policy: ResolvedCleanupPolicy,
    planned: CleanupCounts,
}

impl LanceAdapter {
    /// Builds a dry-run cleanup plan. Nothing is deleted.
    pub async fn plan_version_cleanup(
        &self,
        request: CleanupRequest,
        cancellation: &CancellationToken,
    ) -> Result<CleanupPlan> {
        self.capabilities()
            .require(CapabilityKind::VersionCleanup, "plan version cleanup")?;
        let state = self
            .mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied {
                operation: "plan version cleanup",
            })?;
        if request.max_listed_files == 0 || request.max_listed_files > MAX_CLEANUP_LISTED_FILES {
            return Err(LanceError::invalid_input(
                "max_listed_files",
                format!("listed cleanup files must be in 1..={MAX_CLEANUP_LISTED_FILES}"),
            ));
        }
        let dataset = self.head_dataset(&request.table, cancellation).await?;
        let head = dataset.version_id();
        let versions = cancellable(
            async {
                dataset
                    .versions()
                    .await
                    .map_err(LanceError::lance("list versions for cleanup"))
            },
            cancellation,
        )
        .await?;
        let policy = resolve_policy(&request.retention, &versions)?;
        let explanation = cancellable(
            async {
                dataset
                    .cleanup(lance_policy(&policy))
                    .with_max_candidate_files(request.max_listed_files)
                    .explain()
                    .await
                    .map_err(LanceError::lance("explain version cleanup"))
            },
            cancellation,
        )
        .await?;
        let tags = cancellable(
            async {
                dataset
                    .tags()
                    .list()
                    .await
                    .map_err(LanceError::lance("list tags for cleanup"))
            },
            cancellation,
        )
        .await?;
        let mut protected_tags = tags
            .into_iter()
            .filter(|(_, contents)| contents.branch.is_none())
            .map(|(name, contents)| ProtectedTag {
                name,
                version: contents.version,
            })
            .collect::<Vec<_>>();
        protected_tags.sort_by(|left, right| left.name.cmp(&right.name));
        let versions_selected_by_policy = versions
            .iter()
            .filter(|version| version.version < head && policy_selects(&policy, version))
            .map(|version| version.version)
            .collect();
        let dry_run = counts(&explanation.stats);
        let operation_hash = cleanup_hash(self, &request.table, head, &policy);
        let plan = CleanupPlan {
            plan_id: crate::mutation::next_operation_id(),
            operation_hash: operation_hash.clone(),
            table: request.table.clone(),
            observed_head_version: head,
            retention: request.retention,
            policy: policy.clone(),
            versions_selected_by_policy,
            protected_tags,
            branch_references: branch_references(&explanation),
            dry_run: dry_run.clone(),
            candidates: explanation
                .candidate_files
                .iter()
                .map(|file| CleanupCandidate {
                    path: file.path.clone(),
                    kind: file_kind(file.kind),
                    size_bytes: file.size_bytes,
                    unverified: file.unverified,
                })
                .collect(),
            candidates_truncated: explanation.candidate_files_truncated,
            engine_warnings: explanation.warnings.clone(),
            history_loss: HistoryLossNotice::RemovedVersionsCannotBeCheckedOutOrRestored,
            created_at: Utc::now(),
        };
        let mut plans = state.lock_cleanup_plans();
        while plans.len() >= MAX_PENDING_CLEANUP_PLANS {
            let Some(oldest) = plans.keys().next().copied() else {
                break;
            };
            plans.remove(&oldest);
        }
        plans.insert(
            plan.plan_id,
            CleanupPlanRecord {
                table: request.table,
                operation_hash,
                observed_head_version: head,
                policy,
                planned: dry_run,
            },
        );
        Ok(plan)
    }

    /// Executes a confirmed plan once. Fails without deleting if head moved since planning.
    pub async fn execute_version_cleanup(
        &self,
        confirmation: CleanupConfirmation,
        cancellation: &CancellationToken,
    ) -> Result<CleanupReceipt> {
        self.capabilities()
            .require(CapabilityKind::VersionCleanup, "execute version cleanup")?;
        let state = self
            .mutations
            .clone()
            .ok_or(LanceError::MutationPermissionDenied {
                operation: "execute version cleanup",
            })?;
        let record = {
            let mut plans = state.lock_cleanup_plans();
            let Some(record) = plans.get(&confirmation.plan_id) else {
                return Err(LanceError::InvalidApproval {
                    reason: "the cleanup plan is unknown or was already used".to_owned(),
                });
            };
            if record.operation_hash != confirmation.operation_hash {
                return Err(LanceError::InvalidApproval {
                    reason: "the confirmation does not match the cleanup plan".to_owned(),
                });
            }
            if record.table != confirmation.typed_table_name {
                return Err(LanceError::InvalidApproval {
                    reason: "the typed table name does not match the cleanup target".to_owned(),
                });
            }
            plans
                .remove(&confirmation.plan_id)
                .expect("cleanup plan exists while locked")
        };
        let _commit_guard = state.commit_lock().lock().await;
        let dataset = self.head_dataset(&record.table, cancellation).await?;
        if dataset.version_id() != record.observed_head_version {
            return Err(LanceError::StaleHead {
                expected: record.observed_head_version,
                actual: dataset.version_id(),
            });
        }
        let stats = cancellable(
            async {
                dataset
                    .cleanup(lance_policy(&record.policy))
                    .execute()
                    .await
                    .map_err(LanceError::lance("execute version cleanup"))
            },
            cancellation,
        )
        .await?;
        if let crate::adapter::Inner::Raw {
            dataset: shared, ..
        } = &self.inner
        {
            crate::adapter::replace_dataset(shared, dataset.clone());
        }
        let receipt = CleanupReceipt {
            table: record.table,
            head_version: dataset.version_id(),
            removed: counts(&stats),
            planned: record.planned,
            executed_at: Utc::now(),
        };
        self.audit_cleanup(&receipt, &record.operation_hash).await;
        Ok(receipt)
    }
}

fn resolve_policy(
    retention: &CleanupRetention,
    versions: &[lance::dataset::Version],
) -> Result<ResolvedCleanupPolicy> {
    match retention {
        CleanupRetention::OlderThan(age) => {
            let age = chrono::Duration::from_std(*age)
                .map_err(|_| LanceError::invalid_input("retention", "age is out of range"))?;
            if age.is_zero() {
                return Err(LanceError::invalid_input(
                    "retention",
                    "a cleanup age must be positive",
                ));
            }
            let cutoff = Utc::now()
                .checked_sub_signed(age)
                .ok_or_else(|| LanceError::invalid_input("retention", "age is out of range"))?;
            Ok(ResolvedCleanupPolicy {
                before_timestamp: Some(cutoff),
                before_version: None,
            })
        }
        CleanupRetention::KeepLatest(keep) => {
            if *keep == 0 {
                return Err(LanceError::invalid_input(
                    "retention",
                    "at least one version must be kept",
                ));
            }
            let mut numbers = versions
                .iter()
                .map(|version| version.version)
                .collect::<Vec<_>>();
            numbers.sort_unstable();
            let before_version = if numbers.len() <= *keep {
                numbers.first().copied().unwrap_or(1)
            } else {
                numbers[numbers.len() - keep]
            };
            Ok(ResolvedCleanupPolicy {
                before_timestamp: None,
                before_version: Some(before_version),
            })
        }
        CleanupRetention::BeforeVersion(version) => {
            if *version == 0 {
                return Err(LanceError::invalid_input(
                    "retention",
                    "dataset versions start at 1",
                ));
            }
            Ok(ResolvedCleanupPolicy {
                before_timestamp: None,
                before_version: Some(*version),
            })
        }
    }
}

fn lance_policy(policy: &ResolvedCleanupPolicy) -> CleanupPolicy {
    let mut builder = CleanupPolicyBuilder::default()
        .delete_unverified(false)
        .error_if_tagged_old_versions(false)
        .clean_referenced_branches(false);
    if let Some(timestamp) = policy.before_timestamp {
        builder = builder.before_timestamp(timestamp);
    }
    let mut policy_value = builder.build();
    policy_value.before_version = policy.before_version;
    policy_value
}

fn policy_selects(policy: &ResolvedCleanupPolicy, version: &lance::dataset::Version) -> bool {
    policy
        .before_timestamp
        .is_none_or(|cutoff| version.timestamp < cutoff)
        && policy
            .before_version
            .is_none_or(|before| version.version < before)
}

fn branch_references(explanation: &CleanupExplanation) -> Vec<CleanupBranchReference> {
    let mut references = explanation
        .referenced_branches
        .iter()
        .map(|branch| CleanupBranchReference {
            branch: branch.name.clone(),
            referenced_version: branch.referenced_version,
        })
        .collect::<Vec<_>>();
    references.sort_by(|left, right| left.branch.cmp(&right.branch));
    references
}

fn counts(stats: &RemovalStats) -> CleanupCounts {
    CleanupCounts {
        versions: stats.old_versions,
        bytes: stats.bytes_removed,
        data_files: stats.data_files_removed,
        transaction_files: stats.transaction_files_removed,
        index_files: stats.index_files_removed,
        deletion_files: stats.deletion_files_removed,
        failed_deletes: stats.failed_deletes,
    }
}

fn file_kind(kind: CleanupFileKind) -> CleanupFile {
    match kind {
        CleanupFileKind::Manifest => CleanupFile::Manifest,
        CleanupFileKind::Data => CleanupFile::Data,
        CleanupFileKind::Transaction => CleanupFile::Transaction,
        CleanupFileKind::Index => CleanupFile::Index,
        CleanupFileKind::Deletion => CleanupFile::Deletion,
        CleanupFileKind::TemporaryManifest => CleanupFile::TemporaryManifest,
    }
}

fn cleanup_hash(
    adapter: &LanceAdapter,
    table: &str,
    head: u64,
    policy: &ResolvedCleanupPolicy,
) -> String {
    let mut digest = DigestWriter::new();
    digest.bytes(b"sqlly-lance-cleanup-v1\0");
    digest.text(&adapter.info().path.to_string_lossy());
    digest.text(table);
    digest.u64(head);
    digest.optional_text(
        policy
            .before_timestamp
            .map(|timestamp| timestamp.to_rfc3339())
            .as_deref(),
    );
    digest.u64(policy.before_version.unwrap_or(0));
    digest.hex()
}

pub(crate) type CleanupPlans = BTreeMap<u64, CleanupPlanRecord>;
