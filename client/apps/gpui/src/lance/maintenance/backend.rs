//! The Maintenance panel's backend. One writable adapter serves catalog
//! previews and the jobs that commit them, because the engine keeps issued
//! previews and cleanup plans on the adapter that made them. Commits run as
//! [`MaintenanceJobs`] so the panel can list them with honest statuses.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use chrono::Utc;
use sqlly_core::{ConnectionProfile, DatabaseType};
use sqlly_lance::ddl::{ApprovedCatalogAction, CatalogIntent, CatalogPreview, CatalogReceipt};
use sqlly_lance::history::{CleanupConfirmation, CleanupPlan, CleanupRequest};
use sqlly_lance::index_estimate::{IndexBuildEstimate, IndexBuildEstimateRequest};
use sqlly_lance::jobs::{
    CancelSemantics, JobStatus, JobTarget, MaintenanceJob, MaintenanceJobs, MaintenanceOperation,
    RemoteMaintenanceStatus,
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

    /// Structured remote index-build and compaction status for cloud and
    /// managed connections, or `None` on local connections.
    async fn remote_status(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<Option<RemoteMaintenanceStatus>> {
        let _ = (table, cancellation);
        Ok(None)
    }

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
    raw_previews: std::sync::Mutex<HashMap<u64, CatalogPreview>>,
    next_raw_preview_id: AtomicU64,
}

impl NativeMaintenanceBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            adapter: tokio::sync::Mutex::new(None),
            jobs: MaintenanceJobs::new(),
            raw_previews: std::sync::Mutex::new(HashMap::new()),
            next_raw_preview_id: AtomicU64::new(1),
        }
    }

    async fn writable(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        cached_writable_adapter(&self.adapter, &self.profile, cancellation).await
    }

    async fn read_only(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        open_read_adapter(&self.profile, cancellation).await
    }

    async fn preview_raw(
        &self,
        adapter: &LanceAdapter,
        intent: CatalogIntent,
        cancellation: &CancellationToken,
    ) -> ManagementResult<CatalogPreview> {
        let (observed_version, summary) = match &intent {
            CatalogIntent::CompactTable { table } => {
                let schema = adapter
                    .schema(table, None, cancellation)
                    .await
                    .map_err(ManagementError::from_lance)?;
                (
                    Some(schema.resolved_version),
                    format!(
                        "Compact fragments on `{table}` at version {} without pruning retained versions",
                        schema.resolved_version
                    ),
                )
            }
            CatalogIntent::CreateIndex {
                table,
                column,
                name,
                spec,
            } => {
                if column.trim().is_empty() {
                    return Err(ManagementError::invalid_input(
                        "index column must not be empty",
                    ));
                }
                let schema = adapter
                    .schema(table, None, cancellation)
                    .await
                    .map_err(ManagementError::from_lance)?;
                if schema.arrow_schema.field_with_name(column).is_err() {
                    return Err(ManagementError::invalid_input(format!(
                        "column `{column}` does not exist on `{table}`"
                    )));
                }
                let label = name.as_deref().unwrap_or("<default>");
                (
                    Some(schema.resolved_version),
                    format!(
                        "Create index `{label}` ({spec:?}) on `{table}.{column}` at version {}",
                        schema.resolved_version
                    ),
                )
            }
            CatalogIntent::DropIndex { table, index_name } => {
                if index_name.trim().is_empty() {
                    return Err(ManagementError::invalid_input(
                        "index name must not be empty",
                    ));
                }
                let indexes = adapter
                    .indexes(table, None, cancellation)
                    .await
                    .map_err(ManagementError::from_lance)?;
                if !indexes.indices.iter().any(|idx| idx.name == *index_name) {
                    return Err(ManagementError::invalid_input(format!(
                        "index `{index_name}` does not exist on `{table}`"
                    )));
                }
                (
                    Some(indexes.resolved_version),
                    format!(
                        "Drop index `{index_name}` from `{table}` at version {}",
                        indexes.resolved_version
                    ),
                )
            }
            CatalogIntent::OptimizeIndices {
                table,
                index_names,
                retrain,
            } => {
                let indexes = adapter
                    .indexes(table, None, cancellation)
                    .await
                    .map_err(ManagementError::from_lance)?;
                if indexes.indices.is_empty() {
                    return Err(ManagementError::invalid_input(format!(
                        "table `{table}` has no indices to refresh"
                    )));
                }
                for name in index_names {
                    if !indexes.indices.iter().any(|idx| &idx.name == name) {
                        return Err(ManagementError::invalid_input(format!(
                            "index `{name}` does not exist on `{table}`"
                        )));
                    }
                }
                let scope = if index_names.is_empty() {
                    "all indices".to_owned()
                } else {
                    index_names.join(", ")
                };
                let mode = if *retrain { "Retrain" } else { "Refresh" };
                (
                    Some(indexes.resolved_version),
                    format!(
                        "{mode} {scope} on `{table}` at version {}",
                        indexes.resolved_version
                    ),
                )
            }
            _ => {
                return adapter
                    .preview_catalog_action(intent, cancellation)
                    .await
                    .map_err(ManagementError::from_lance);
            }
        };

        let preview_id = self.next_raw_preview_id.fetch_add(1, Ordering::Relaxed);
        let operation_hash = raw_operation_hash(preview_id, observed_version, &intent);
        let preview = CatalogPreview {
            preview_id,
            backend: BackendKind::RawLance,
            table: intent.table().to_owned(),
            observed_version,
            operation_hash,
            summary,
            intent,
            created_at: Utc::now(),
        };
        let mut previews = self
            .raw_previews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        previews.insert(preview_id, preview.clone());
        Ok(preview)
    }

    fn consume_raw_preview(
        &self,
        approval: &ApprovedCatalogAction,
    ) -> ManagementResult<CatalogPreview> {
        let mut previews = self
            .raw_previews
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(preview) = previews.remove(&approval.preview_id) else {
            return Err(ManagementError::invalid_input(
                "preview approval is missing or already consumed",
            ));
        };
        if preview.operation_hash != approval.operation_hash {
            return Err(ManagementError::invalid_input(
                "operation hash does not match the preview",
            ));
        }
        Ok(preview)
    }

    async fn run_raw_catalog_job(
        &self,
        adapter: &LanceAdapter,
        job_id: u64,
        preview: CatalogPreview,
        cancellation: CancellationToken,
    ) -> ManagementResult<MaintenanceJob> {
        match preview.intent {
            CatalogIntent::CompactTable { table } => {
                self.run_linked(
                    job_id,
                    cancellation,
                    adapter.run_raw_compaction_job(&self.jobs, job_id, &table),
                )
                .await
            }
            CatalogIntent::CreateIndex {
                table,
                column,
                name,
                spec,
            } => {
                self.run_linked(
                    job_id,
                    cancellation,
                    adapter
                        .run_raw_create_index_job(&self.jobs, job_id, &table, &column, name, spec),
                )
                .await
            }
            CatalogIntent::DropIndex { table, index_name } => {
                self.run_linked(
                    job_id,
                    cancellation,
                    adapter.run_raw_drop_index_job(&self.jobs, job_id, &table, &index_name),
                )
                .await
            }
            CatalogIntent::OptimizeIndices {
                table,
                index_names,
                retrain,
            } => {
                self.run_linked(
                    job_id,
                    cancellation,
                    adapter.run_raw_optimize_indices_job(
                        &self.jobs,
                        job_id,
                        &table,
                        index_names,
                        retrain,
                    ),
                )
                .await
            }
            _ => Err(ManagementError::unsupported(
                "table catalog action is not supported on standalone raw Lance datasets",
            )),
        }
    }

    async fn commit_raw_preview(
        &self,
        adapter: &LanceAdapter,
        preview: CatalogPreview,
        cancellation: &CancellationToken,
    ) -> ManagementResult<CatalogReceipt> {
        match preview.intent {
            CatalogIntent::CompactTable { table } => adapter
                .compact_raw_dataset(&table, cancellation)
                .await
                .map(|receipt| receipt.to_catalog_receipt())
                .map_err(ManagementError::from_lance),
            CatalogIntent::CreateIndex {
                table,
                column,
                name,
                spec,
            } => adapter
                .create_raw_index(&table, &column, name.as_deref(), &spec, cancellation)
                .await
                .map(|receipt| receipt.to_catalog_receipt())
                .map_err(ManagementError::from_lance),
            CatalogIntent::DropIndex { table, index_name } => adapter
                .drop_raw_index(&table, &index_name, cancellation)
                .await
                .map(|receipt| receipt.to_catalog_receipt())
                .map_err(ManagementError::from_lance),
            CatalogIntent::OptimizeIndices {
                table,
                index_names,
                retrain,
            } => adapter
                .optimize_raw_indices(&table, &index_names, retrain, cancellation)
                .await
                .map(|receipt| receipt.to_catalog_receipt())
                .map_err(ManagementError::from_lance),
            _ => Err(ManagementError::unsupported(
                "table catalog action is not supported on standalone raw Lance datasets",
            )),
        }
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
        if adapter.backend() == BackendKind::RawLance {
            return self.preview_raw(&adapter, intent, &cancellation).await;
        }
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
        if adapter.backend() == BackendKind::RawLance {
            let preview = self.consume_raw_preview(&approval)?;
            return self
                .commit_raw_preview(&adapter, preview, &cancellation)
                .await;
        }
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
        let is_managed = adapter
            .info()
            .remote
            .as_ref()
            .is_some_and(|r| r.location.is_managed());
        let remote_guidance =
            adapter.info().remote.is_some().then(|| {
                sqlly_lance::remote::remote_maintenance_guidance(capabilities, is_managed)
            });
        Ok(MaintenanceSupport {
            catalog_actions: matches!(
                adapter.backend(),
                BackendKind::EmbeddedLanceDb | BackendKind::RawLance
            ),
            index_maintenance: availability(CapabilityKind::IndexMaintenance),
            version_cleanup: availability(CapabilityKind::VersionCleanup),
            is_managed,
            remote_guidance,
        })
    }

    async fn remote_status(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<Option<RemoteMaintenanceStatus>> {
        if !self.profile.is_lance_remote() {
            return Ok(None);
        }
        let adapter = self.read_only(&cancellation).await?;
        let status = adapter
            .remote_maintenance_status(table, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(Some(status))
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
        if adapter.backend() == BackendKind::RawLance {
            let preview = self.consume_raw_preview(&approval)?;
            return self
                .run_raw_catalog_job(&adapter, job_id, preview, cancellation)
                .await;
        }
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

/// Deterministic short hex hash for raw `.lance` maintenance preview approvals.
fn raw_operation_hash(
    preview_id: u64,
    observed_version: Option<u64>,
    intent: &CatalogIntent,
) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let mut feed = |bytes: &[u8]| {
        for &byte in bytes {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
    };
    feed(&preview_id.to_le_bytes());
    feed(&observed_version.unwrap_or(0).to_le_bytes());
    if let Ok(json) = serde_json::to_vec(intent) {
        feed(&json);
    }
    format!("{hash:016x}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_profile() -> ConnectionProfile {
        let mut profile = ConnectionProfile::sql_login(
            "raw",
            "/tmp/sample.lance",
            "",
            sqlly_core::SecretRef {
                provider: sqlly_core::SecretProvider::InMemory,
                key: String::new(),
            },
        );
        profile.database_type = DatabaseType::Lance;
        profile
    }

    #[test]
    fn raw_preview_approval_requires_matching_hash_and_is_single_use() {
        let backend = NativeMaintenanceBackend::new(raw_profile());
        let intent = CatalogIntent::CompactTable {
            table: "items".into(),
        };
        let hash = raw_operation_hash(1, Some(3), &intent);
        let preview = CatalogPreview {
            preview_id: 1,
            backend: BackendKind::RawLance,
            table: "items".into(),
            observed_version: Some(3),
            operation_hash: hash.clone(),
            summary: "Compact items".into(),
            intent: intent.clone(),
            created_at: Utc::now(),
        };
        backend
            .raw_previews
            .lock()
            .unwrap()
            .insert(1, preview.clone());

        // Mismatched hash fails and consumes the preview (single-use).
        let wrong = ApprovedCatalogAction {
            preview_id: 1,
            operation_hash: "0000000000000000".into(),
        };
        assert!(backend.consume_raw_preview(&wrong).is_err());
        assert!(backend.consume_raw_preview(&wrong).is_err());

        // Re-insert and consume with matching hash.
        backend.raw_previews.lock().unwrap().insert(1, preview);
        let ok = ApprovedCatalogAction {
            preview_id: 1,
            operation_hash: hash,
        };
        let consumed = backend.consume_raw_preview(&ok).unwrap();
        assert_eq!(consumed.intent, intent);
        assert!(backend.consume_raw_preview(&ok).is_err());
    }
}
