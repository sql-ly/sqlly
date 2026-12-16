//! The Maintenance panel's backend. One writable adapter serves catalog
//! previews and the jobs that commit them, because the engine keeps issued
//! previews and cleanup plans on the adapter that made them. Commits run as
//! [`MaintenanceJobs`] so the panel can list them with honest statuses.

use std::path::PathBuf;
use std::sync::Arc;

use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogPreview, CatalogReceipt};
use sqlly_lance::history::{CleanupConfirmation, CleanupPlan, CleanupRequest};
use sqlly_lance::index_estimate::{IndexBuildEstimate, IndexBuildEstimateRequest};
use sqlly_lance::jobs::{
    CancelSemantics, JobStatus, JobTarget, MaintenanceJob, MaintenanceJobs, MaintenanceOperation,
};
use sqlly_lance::{
    BackendKind, CancellationToken, CapabilityKind, CapabilityState, IndexBuildSpec, IndexList,
    LanceAdapter,
};

use super::super::lab_backend::{CatalogBackend, LabSchema};
use super::super::management_backend::{
    ManagementError, ManagementResult, cached_writable_adapter, open_read_adapter,
};
use super::super::management_model::WritePermission;
use super::capability_model::{Availability, MaintenanceSupport};

/// Catalog previews plus jobs, cleanup plans and build estimates.
#[async_trait::async_trait]
pub trait MaintenanceBackend: CatalogBackend {
    /// What this connection allows for index maintenance and cleanup.
    async fn support(
        &self,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceSupport>;

    /// A dry-run cleanup plan; nothing is deleted.
    async fn plan_cleanup(
        &self,
        request: CleanupRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<CleanupPlan>;

    /// Queues a job and returns it right away so the list can show it.
    fn enqueue(&self, table: &str, operation: MaintenanceOperation) -> MaintenanceJob;

    /// Runs a queued catalog job. Cancelling `cancellation` asks the job to
    /// stop; the job's own status says whether it did.
    async fn run_catalog_job(
        &self,
        job_id: u64,
        approval: ApprovedCatalogAction,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceJob>;

    /// Runs a queued cleanup job with the user's typed confirmation.
    async fn run_cleanup_job(
        &self,
        job_id: u64,
        confirmation: CleanupConfirmation,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceJob>;

    /// Newest first.
    fn jobs(&self) -> Vec<MaintenanceJob>;

    fn request_cancel(&self, job_id: u64) -> ManagementResult<JobStatus>;

    /// Times a real index build on a sample; never guesses.
    async fn estimate_index_build(
        &self,
        table: &str,
        column: &str,
        spec: IndexBuildSpec,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexBuildEstimate>;
}

pub type SharedMaintenanceBackend = Arc<dyn MaintenanceBackend>;

pub struct NativeMaintenanceBackend {
    profile: ConnectionProfile,
    adapter: tokio::sync::Mutex<Option<LanceAdapter>>,
    jobs: MaintenanceJobs,
}

impl NativeMaintenanceBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            adapter: tokio::sync::Mutex::new(None),
            jobs: MaintenanceJobs::new(),
        }
    }

    async fn writable(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        cached_writable_adapter(&self.adapter, &self.profile, cancellation).await
    }

    async fn read_only(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        open_read_adapter(&self.profile, cancellation).await
    }

    /// Runs `work` while forwarding a cancellation of `cancellation` to the
    /// job, so Escape in the panel reaches the engine.
    async fn run_linked<F>(
        &self,
        job_id: u64,
        cancellation: CancellationToken,
        work: F,
    ) -> ManagementResult<MaintenanceJob>
    where
        F: std::future::Future<Output = sqlly_lance::Result<MaintenanceJob>>,
    {
        let jobs = self.jobs.clone();
        let watcher = tokio::spawn(async move {
            cancellation.cancelled().await;
            let _ = jobs.request_cancel(job_id);
        });
        let outcome = work.await;
        watcher.abort();
        outcome.map_err(ManagementError::from_lance)
    }
}

#[async_trait::async_trait]
impl CatalogBackend for NativeMaintenanceBackend {
    async fn schema(
        &self,
        table: &str,
        version: Option<u64>,
        cancellation: CancellationToken,
    ) -> ManagementResult<LabSchema> {
        let adapter = self.read_only(&cancellation).await?;
        let metadata = adapter
            .schema(table, version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(LabSchema::from_metadata(&metadata))
    }

    async fn indexes(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexList> {
        let adapter = self.read_only(&cancellation).await?;
        adapter
            .indexes(table, None, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn preview(
        &self,
        intent: CatalogIntent,
        cancellation: CancellationToken,
    ) -> ManagementResult<CatalogPreview> {
        let adapter = self.writable(&cancellation).await?;
        adapter
            .preview_catalog_action(intent, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn commit(
        &self,
        approval: ApprovedCatalogAction,
        cancellation: CancellationToken,
    ) -> ManagementResult<CatalogReceipt> {
        let adapter = self.writable(&cancellation).await?;
        adapter
            .commit_catalog_action(approval, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }
}

#[async_trait::async_trait]
impl MaintenanceBackend for NativeMaintenanceBackend {
    async fn support(
        &self,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceSupport> {
        // A profile without the write opt-in reports the engine's write kinds
        // as permission-gated; the panel's own write check explains that.
        let adapter = if WritePermission::from_profile(&self.profile, None).context_allows_writes()
        {
            self.writable(&cancellation).await?
        } else {
            self.read_only(&cancellation).await?
        };
        let capabilities = adapter.capabilities();
        let availability = |kind| {
            capabilities
                .get(kind)
                .map_or(Availability::new(CapabilityState::Unknown, None), |cap| {
                    Availability::new(cap.state, cap.reason.clone())
                })
        };
        Ok(MaintenanceSupport {
            catalog_actions: adapter.backend() == BackendKind::EmbeddedLanceDb,
            index_maintenance: availability(CapabilityKind::IndexMaintenance),
            version_cleanup: availability(CapabilityKind::VersionCleanup),
        })
    }

    async fn plan_cleanup(
        &self,
        request: CleanupRequest,
        cancellation: CancellationToken,
    ) -> ManagementResult<CleanupPlan> {
        let adapter = self.writable(&cancellation).await?;
        adapter
            .plan_version_cleanup(request, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    fn enqueue(&self, table: &str, operation: MaintenanceOperation) -> MaintenanceJob {
        let backend = match self.profile.database_type {
            DatabaseType::LanceDb => BackendKind::EmbeddedLanceDb,
            _ => BackendKind::RawLance,
        };
        let target = JobTarget {
            backend,
            path: PathBuf::from(&self.profile.server),
            table: table.to_owned(),
        };
        // Local adapters cancel cooperatively; nothing keeps running once
        // SQLLY stops.
        self.jobs
            .enqueue(target, operation, CancelSemantics::LocalBestEffort)
    }

    async fn run_catalog_job(
        &self,
        job_id: u64,
        approval: ApprovedCatalogAction,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceJob> {
        let adapter = self.writable(&cancellation).await?;
        self.run_linked(
            job_id,
            cancellation,
            adapter.run_catalog_job(&self.jobs, job_id, approval),
        )
        .await
    }

    async fn run_cleanup_job(
        &self,
        job_id: u64,
        confirmation: CleanupConfirmation,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceJob> {
        let adapter = self.writable(&cancellation).await?;
        self.run_linked(
            job_id,
            cancellation,
            adapter.run_cleanup_job(&self.jobs, job_id, confirmation),
        )
        .await
    }

    fn jobs(&self) -> Vec<MaintenanceJob> {
        let mut jobs = self.jobs.list();
        jobs.reverse();
        jobs
    }

    fn request_cancel(&self, job_id: u64) -> ManagementResult<JobStatus> {
        self.jobs
            .request_cancel(job_id)
            .map_err(ManagementError::from_lance)
    }

    async fn estimate_index_build(
        &self,
        table: &str,
        column: &str,
        spec: IndexBuildSpec,
        cancellation: CancellationToken,
    ) -> ManagementResult<IndexBuildEstimate> {
        // The sample build only reads the table; it writes to a scratch
        // database outside the dataset.
        let adapter = self.read_only(&cancellation).await?;
        let scratch = std::env::temp_dir().join("sqlly-index-estimate");
        std::fs::create_dir_all(&scratch)
            .map_err(|error| ManagementError::failed(format!("{}: {error}", scratch.display())))?;
        let request = IndexBuildEstimateRequest::new(table, column, spec, scratch);
        adapter
            .estimate_index_build(request, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }
}
