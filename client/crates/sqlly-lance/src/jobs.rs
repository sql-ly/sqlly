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
use crate::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogReceipt};
use crate::error::{LanceError, Result};
use crate::history::{CleanupConfirmation, CleanupReceipt, CleanupRetention};
use crate::model::BackendKind;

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

impl LanceAdapter {
    /// The target and cancel semantics for a maintenance job on this connection.
    pub fn job_target(&self, table: impl Into<String>) -> (JobTarget, CancelSemantics) {
        (
            JobTarget {
                backend: self.backend(),
                path: self.info().path.clone(),
                table: table.into(),
            },
            CancelSemantics::LocalBestEffort,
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
