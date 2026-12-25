//! Maintenance job tracking (spec IDX "Jobs" and the 8.4 `MaintenanceJob` entity).
//!
//! A job records what ran, against which target, and how it ended. Status only moves forward
//! through the states below. Cancelling is engine-dependent: local work can be abandoned at an
//! await point, but if the engine was already committing, the outcome is reported as `Unknown`
//! rather than guessed.

use std::collections::BTreeMap;
use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::LanceAdapter;
use crate::adapter::ResolvedTable;
use crate::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogReceipt, IndexBuildSpec};
use crate::error::{LanceError, Result};
use crate::history::{CleanupConfirmation, CleanupReceipt, CleanupRetention};
use crate::model::{BackendKind, CapabilityKind, CapabilityState};
use crate::stream::cancellable;

const MAX_RETAINED_JOBS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Queued,
    Running,
    CancelRequested,
    Succeeded,
    Failed,
    /// The job may or may not have committed; refresh the table to find out.
    Unknown,
}

impl JobStatus {
    pub fn is_finished(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Unknown)
    }
}

/// What cancelling a job can actually do on its backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CancelSemantics {
    /// Local work stops at the next await point. A cancel that arrives while the engine is
    /// committing leaves the outcome unknown.
    LocalBestEffort,
    /// The work runs on a server; closing SQLLY or cancelling here may not stop it.
    RemoteMayContinue,
    NotCancellable,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobTarget {
    pub backend: BackendKind,
    pub path: PathBuf,
    pub table: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MaintenanceOperation {
    Catalog(CatalogIntent),
    VersionCleanup { retention: CleanupRetention },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JobReceipt {
    Catalog(CatalogReceipt),
    Cleanup(CleanupReceipt),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceJob {
    pub id: u64,
    pub target: JobTarget,
    pub operation: MaintenanceOperation,
    /// Server-side job id for remote backends; local jobs have none.
    pub backend_job_id: Option<String>,
    pub status: JobStatus,
    pub cancel: CancelSemantics,
    pub created_at: DateTime<Utc>,
    pub started_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub receipt: Option<JobReceipt>,
    pub error: Option<String>,
}

struct JobEntry {
    job: MaintenanceJob,
    cancellation: CancellationToken,
}

/// A shared, bounded registry of maintenance jobs. Cloning shares the same registry.
#[derive(Clone, Default)]
pub struct MaintenanceJobs {
    entries: Arc<Mutex<BTreeMap<u64, JobEntry>>>,
}

impl MaintenanceJobs {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn enqueue(
        &self,
        target: JobTarget,
        operation: MaintenanceOperation,
        cancel: CancelSemantics,
    ) -> MaintenanceJob {
        let job = MaintenanceJob {
            id: crate::mutation::next_operation_id(),
            target,
            operation,
            backend_job_id: None,
            status: JobStatus::Queued,
            cancel,
            created_at: Utc::now(),
            started_at: None,
            finished_at: None,
            receipt: None,
            error: None,
        };
        let mut entries = self.lock();
        while entries.len() >= MAX_RETAINED_JOBS {
            let Some(oldest_finished) = entries
                .iter()
                .find(|(_, entry)| entry.job.status.is_finished())
                .map(|(id, _)| *id)
            else {
                break;
            };
            entries.remove(&oldest_finished);
        }
        entries.insert(
            job.id,
            JobEntry {
                job: job.clone(),
                cancellation: CancellationToken::new(),
            },
        );
        job
    }

    pub fn get(&self, id: u64) -> Option<MaintenanceJob> {
        self.lock().get(&id).map(|entry| entry.job.clone())
    }

    /// Jobs in creation order.
    pub fn list(&self) -> Vec<MaintenanceJob> {
        self.lock()
            .values()
            .map(|entry| entry.job.clone())
            .collect()
    }

    /// Asks a queued or running job to stop. Returns the status after the request.
    pub fn request_cancel(&self, id: u64) -> Result<JobStatus> {
        let mut entries = self.lock();
        let entry = entries
            .get_mut(&id)
            .ok_or_else(|| LanceError::invalid_input("job", format!("job {id} is unknown")))?;
        if entry.job.status.is_finished() {
            return Ok(entry.job.status);
        }
        if entry.job.cancel == CancelSemantics::NotCancellable {
            return Err(LanceError::unsupported(
                "cancel job",
                "this job cannot be cancelled once queued",
            ));
        }
        entry.job.status = JobStatus::CancelRequested;
        entry.cancellation.cancel();
        Ok(entry.job.status)
    }

    /// Runs `work` as job `id`, recording each transition. The future receives the job's
    /// cancellation token.
    pub async fn run<F, Fut>(&self, id: u64, work: F) -> Result<MaintenanceJob>
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: Future<Output = Result<JobReceipt>>,
    {
        let cancellation = {
            let mut entries = self.lock();
            let entry = entries
                .get_mut(&id)
                .ok_or_else(|| LanceError::invalid_input("job", format!("job {id} is unknown")))?;
            match entry.job.status {
                JobStatus::Queued => {}
                JobStatus::CancelRequested => {
                    finish(
                        &mut entry.job,
                        JobStatus::Failed,
                        None,
                        Some("cancelled before it started; nothing was changed".to_owned()),
                    );
                    return Ok(entry.job.clone());
                }
                status => {
                    return Err(LanceError::invalid_input(
                        "job",
                        format!("job {id} is {status:?} and cannot start again"),
                    ));
                }
            }
            entry.job.status = JobStatus::Running;
            entry.job.started_at = Some(Utc::now());
            entry.cancellation.clone()
        };
        let outcome = work(cancellation).await;
        let mut entries = self.lock();
        let entry = entries
            .get_mut(&id)
            .ok_or_else(|| LanceError::invalid_input("job", format!("job {id} was evicted")))?;
        match outcome {
            Ok(receipt) => finish(&mut entry.job, JobStatus::Succeeded, Some(receipt), None),
            Err(LanceError::Cancelled) => finish(
                &mut entry.job,
                JobStatus::Unknown,
                None,
                Some(
                    "cancelled while running; the engine may already have committed, so refresh the table to check"
                        .to_owned(),
                ),
            ),
            Err(error) if outcome_unknown(&error) => {
                finish(&mut entry.job, JobStatus::Unknown, None, Some(error.to_string()))
            }
            Err(error) => finish(&mut entry.job, JobStatus::Failed, None, Some(error.to_string())),
        }
        Ok(entry.job.clone())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<u64, JobEntry>> {
        self.entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Receipt returned after compacting a standalone raw `.lance` dataset (or local table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawCompactionReceipt {
    pub table: String,
    pub previous_version: u64,
    pub new_version: u64,
    pub fragments_removed: usize,
    pub fragments_added: usize,
    pub files_removed: usize,
    pub files_added: usize,
    pub committed_at: DateTime<Utc>,
}

impl RawCompactionReceipt {
    pub fn to_catalog_receipt(&self) -> CatalogReceipt {
        CatalogReceipt {
            table: self.table.clone(),
            previous_version: Some(self.previous_version),
            new_version: Some(self.new_version),
            operation_hash: format!("raw-compact:{}:{}", self.table, self.new_version),
            summary: format!(
                "Compacted fragments on `{}` ({} -> {})",
                self.table, self.previous_version, self.new_version
            ),
            details: Some(format!(
                "fragments_removed={}, fragments_added={}, files_removed={}, files_added={}",
                self.fragments_removed, self.fragments_added, self.files_removed, self.files_added
            )),
            committed_at: self.committed_at,
        }
    }
}

/// Receipt returned after creating, dropping, or optimizing indices on a raw `.lance` dataset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawIndexReceipt {
    pub table: String,
    pub previous_version: u64,
    pub new_version: u64,
    pub index_name: Option<String>,
    pub summary: String,
    pub committed_at: DateTime<Utc>,
}

impl RawIndexReceipt {
    pub fn to_catalog_receipt(&self) -> CatalogReceipt {
        CatalogReceipt {
            table: self.table.clone(),
            previous_version: Some(self.previous_version),
            new_version: Some(self.new_version),
            operation_hash: format!("raw-index:{}:{}", self.table, self.new_version),
            summary: self.summary.clone(),
            details: self.index_name.clone(),
            committed_at: self.committed_at,
        }
    }
}

/// High-level maintenance state reported for a table, especially on managed
/// LanceDB Cloud and Enterprise connections where compaction and index builds
/// run asynchronously on the server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum RemoteMaintenanceState {
    /// Server-owned maintenance; no client-side action is required or permitted.
    ServerManaged,
    /// One or more indices still have unindexed rows being processed.
    IndexingInProgress { unindexed_rows: u64 },
    /// Small uncompacted fragments or deleted rows were reported.
    CompactionRecommended {
        num_fragments: u64,
        num_small_fragments: u64,
        num_deleted_rows: Option<u64>,
    },
    /// Indices and fragments appear up to date.
    Healthy,
    /// The remote server did not expose maintenance or index statistics.
    Unavailable { reason: String },
}

/// Per-index build and coverage status returned by [`LanceAdapter::remote_maintenance_status`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteIndexStatus {
    pub name: String,
    pub index_type: String,
    pub columns: Vec<String>,
    pub indexed_rows: Option<u64>,
    pub unindexed_rows: Option<u64>,
    pub is_building: bool,
}

/// Fragment and deletion statistics for compaction readiness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteCompactionStatus {
    pub num_fragments: Option<u64>,
    pub num_small_fragments: Option<u64>,
    pub num_deleted_rows: Option<u64>,
    pub server_managed: bool,
}

/// Structured remote index-build and compaction status for a table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMaintenanceStatus {
    pub table: String,
    pub is_managed: bool,
    pub state: RemoteMaintenanceState,
    pub indices: Vec<RemoteIndexStatus>,
    pub compaction: RemoteCompactionStatus,
    pub guidance: String,
}

impl LanceAdapter {
    /// The target and cancel semantics for a maintenance job on this connection.
    pub fn job_target(&self, table: impl Into<String>) -> (JobTarget, CancelSemantics) {
        let cancel = if self
            .info()
            .remote
            .as_ref()
            .is_some_and(|r| r.location.is_managed())
        {
            CancelSemantics::RemoteMayContinue
        } else {
            CancelSemantics::LocalBestEffort
        };
        (
            JobTarget {
                backend: self.backend(),
                path: self.info().path.clone(),
                table: table.into(),
            },
            cancel,
        )
    }

    /// Commits an approved catalog action as job `job_id` in `jobs`.
    pub async fn run_catalog_job(
        &self,
        jobs: &MaintenanceJobs,
        job_id: u64,
        approval: ApprovedCatalogAction,
    ) -> Result<MaintenanceJob> {
        jobs.run(job_id, |cancellation| async move {
            self.commit_catalog_action(approval, &cancellation)
                .await
                .map(JobReceipt::Catalog)
        })
        .await
    }

    /// Executes a confirmed version cleanup as job `job_id` in `jobs`.
    pub async fn run_cleanup_job(
        &self,
        jobs: &MaintenanceJobs,
        job_id: u64,
        confirmation: CleanupConfirmation,
    ) -> Result<MaintenanceJob> {
        jobs.run(job_id, |cancellation| async move {
            self.execute_version_cleanup(confirmation, &cancellation)
                .await
                .map(JobReceipt::Cleanup)
        })
        .await
    }

    /// Compacts a standalone raw `.lance` dataset as job `job_id` in `jobs`.
    pub async fn run_raw_compaction_job(
        &self,
        jobs: &MaintenanceJobs,
        job_id: u64,
        table: &str,
    ) -> Result<MaintenanceJob> {
        let table = table.to_owned();
        jobs.run(job_id, |cancellation| async move {
            self.compact_raw_dataset(&table, &cancellation)
                .await
                .map(|receipt| JobReceipt::Catalog(receipt.to_catalog_receipt()))
        })
        .await
    }

    /// Creates an index on a standalone raw `.lance` dataset as job `job_id` in `jobs`.
    pub async fn run_raw_create_index_job(
        &self,
        jobs: &MaintenanceJobs,
        job_id: u64,
        table: &str,
        column: &str,
        name: Option<String>,
        spec: IndexBuildSpec,
    ) -> Result<MaintenanceJob> {
        let table = table.to_owned();
        let column = column.to_owned();
        jobs.run(job_id, |cancellation| async move {
            self.create_raw_index(&table, &column, name.as_deref(), &spec, &cancellation)
                .await
                .map(|receipt| JobReceipt::Catalog(receipt.to_catalog_receipt()))
        })
        .await
    }

    /// Drops an index from a standalone raw `.lance` dataset as job `job_id` in `jobs`.
    pub async fn run_raw_drop_index_job(
        &self,
        jobs: &MaintenanceJobs,
        job_id: u64,
        table: &str,
        index_name: &str,
    ) -> Result<MaintenanceJob> {
        let table = table.to_owned();
        let index_name = index_name.to_owned();
        jobs.run(job_id, |cancellation| async move {
            self.drop_raw_index(&table, &index_name, &cancellation)
                .await
                .map(|receipt| JobReceipt::Catalog(receipt.to_catalog_receipt()))
        })
        .await
    }

    /// Refreshes or retrains indices on a standalone raw `.lance` dataset as job `job_id` in `jobs`.
    pub async fn run_raw_optimize_indices_job(
        &self,
        jobs: &MaintenanceJobs,
        job_id: u64,
        table: &str,
        index_names: Vec<String>,
        retrain: bool,
    ) -> Result<MaintenanceJob> {
        let table = table.to_owned();
        jobs.run(job_id, |cancellation| async move {
            self.optimize_raw_indices(&table, &index_names, retrain, &cancellation)
                .await
                .map(|receipt| JobReceipt::Catalog(receipt.to_catalog_receipt()))
        })
        .await
    }

    /// Inspects index-build and compaction status for `table`, returning structured
    /// status and guidance rather than opaque errors when a remote LanceDB Cloud
    /// or Enterprise deployment reports server-managed or partially available metrics.
    pub async fn remote_maintenance_status(
        &self,
        table: &str,
        cancellation: &CancellationToken,
    ) -> Result<RemoteMaintenanceStatus> {
        let is_managed = self
            .info()
            .remote
            .as_ref()
            .is_some_and(|r| r.location.is_managed());
        let server_managed = is_managed
            || self
                .capabilities()
                .get(CapabilityKind::IndexMaintenance)
                .is_some_and(|c| c.state == CapabilityState::ServerManaged);
        let guidance = crate::remote::remote_maintenance_guidance(self.capabilities(), is_managed);

        let resolved = match self.resolve_table(table, None, cancellation).await {
            Ok(resolved) => resolved,
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(error) if is_managed => {
                let reason = self.describe_error(&error);
                return Ok(RemoteMaintenanceStatus {
                    table: table.to_owned(),
                    is_managed,
                    state: RemoteMaintenanceState::Unavailable { reason },
                    indices: Vec::new(),
                    compaction: RemoteCompactionStatus {
                        num_fragments: None,
                        num_small_fragments: None,
                        num_deleted_rows: None,
                        server_managed,
                    },
                    guidance,
                });
            }
            Err(error) => return Err(error),
        };

        let mut notes: Vec<String> = Vec::new();
        let mut indices = Vec::new();
        match self.indexes(table, None, cancellation).await {
            Ok(index_list) => {
                for index in index_list.indices {
                    let mut indexed_rows = index.indexed_rows;
                    let mut unindexed_rows = index.unindexed_rows;
                    if (indexed_rows.is_none() || unindexed_rows.is_none())
                        && let ResolvedTable::Embedded { table: handle, .. } = &resolved
                        && let Ok(Some(stats)) = cancellable(
                            async {
                                handle
                                    .index_stats(&index.name)
                                    .await
                                    .map_err(LanceError::lancedb("read index stats"))
                            },
                            cancellation,
                        )
                        .await
                    {
                        indexed_rows = Some(stats.num_indexed_rows as u64);
                        unindexed_rows = Some(stats.num_unindexed_rows as u64);
                    }
                    let is_building = unindexed_rows.is_some_and(|rows| rows > 0);
                    indices.push(RemoteIndexStatus {
                        name: index.name,
                        index_type: index.index_type,
                        columns: index.columns,
                        indexed_rows,
                        unindexed_rows,
                        is_building,
                    });
                }
            }
            Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
            Err(error) => {
                notes.push(format!(
                    "Index status unavailable: {}",
                    self.describe_error(&error)
                ));
            }
        }

        let compaction = match &resolved {
            ResolvedTable::Embedded { table: handle, .. } => {
                match cancellable(
                    async {
                        handle
                            .stats()
                            .await
                            .map_err(LanceError::lancedb("read table stats"))
                    },
                    cancellation,
                )
                .await
                {
                    Ok(stats) => RemoteCompactionStatus {
                        num_fragments: Some(stats.fragment_stats.num_fragments as u64),
                        num_small_fragments: Some(stats.fragment_stats.num_small_fragments as u64),
                        num_deleted_rows: stats.num_deleted_rows.map(|n| n as u64),
                        server_managed,
                    },
                    Err(LanceError::Cancelled) => return Err(LanceError::Cancelled),
                    Err(error) => {
                        notes.push(format!(
                            "Fragment statistics unavailable: {}",
                            self.describe_error(&error)
                        ));
                        RemoteCompactionStatus {
                            num_fragments: None,
                            num_small_fragments: None,
                            num_deleted_rows: None,
                            server_managed,
                        }
                    }
                }
            }
            ResolvedTable::Raw { dataset, .. } => {
                let fragments = dataset.get_fragments();
                let num_fragments = fragments.len() as u64;
                let deleted: u64 = fragments
                    .iter()
                    .filter_map(|frag| frag.metadata().deletion_file.as_ref())
                    .filter_map(|df| df.num_deleted_rows)
                    .map(|n| n as u64)
                    .sum();
                RemoteCompactionStatus {
                    num_fragments: Some(num_fragments),
                    num_small_fragments: None,
                    num_deleted_rows: Some(deleted),
                    server_managed,
                }
            }
        };

        let total_unindexed: u64 = indices.iter().filter_map(|idx| idx.unindexed_rows).sum();

        let state = if total_unindexed > 0 {
            RemoteMaintenanceState::IndexingInProgress {
                unindexed_rows: total_unindexed,
            }
        } else if compaction.num_small_fragments.is_some_and(|n| n > 0)
            || compaction.num_deleted_rows.is_some_and(|n| n > 0)
        {
            RemoteMaintenanceState::CompactionRecommended {
                num_fragments: compaction.num_fragments.unwrap_or(0),
                num_small_fragments: compaction.num_small_fragments.unwrap_or(0),
                num_deleted_rows: compaction.num_deleted_rows,
            }
        } else if !notes.is_empty() && indices.is_empty() && compaction.num_fragments.is_none() {
            RemoteMaintenanceState::Unavailable {
                reason: notes.join("; "),
            }
        } else if server_managed {
            RemoteMaintenanceState::ServerManaged
        } else {
            RemoteMaintenanceState::Healthy
        };

        let full_guidance = if notes.is_empty() {
            guidance
        } else {
            format!("{guidance} ({})", notes.join("; "))
        };

        Ok(RemoteMaintenanceStatus {
            table: table.to_owned(),
            is_managed,
            state,
            indices,
            compaction,
            guidance: full_guidance,
        })
    }
}

fn finish(
    job: &mut MaintenanceJob,
    status: JobStatus,
    receipt: Option<JobReceipt>,
    error: Option<String>,
) {
    job.status = status;
    job.finished_at = Some(Utc::now());
    job.receipt = receipt;
    job.error = error;
}

/// Failures after which the engine may have changed the dataset: an ambiguous commit, or a
/// cleanup that can fail part-way through deleting files.
fn outcome_unknown(error: &LanceError) -> bool {
    match error {
        LanceError::MutationOutcomeUnknown { .. } => true,
        LanceError::Lance { operation, .. } => *operation == "execute version cleanup",
        _ => false,
    }
}
