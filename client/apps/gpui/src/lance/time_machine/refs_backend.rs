//! Tags, branches, read-only checkouts and safe experiments for one Lance
//! table. Reads open the dataset read-only; every change goes through the
//! profile's writable adapter, so read-only profiles are refused by the same
//! checks as data changes.

use std::path::PathBuf;
use std::sync::Arc;

use sqlly_core::ConnectionProfile;
use sqlly_lance::history::DatasetRefs;
use sqlly_lance::{
    BranchInfo, CancellationToken, DisposableCopy, ExperimentTarget, LanceAdapter, RefSelector,
    TagInfo,
};

use super::super::management_backend::{
    ManagementError, ManagementResult, cached_writable_adapter, open_read_adapter,
};

/// Where a read-only checkout landed. The checkout's adapter is not kept:
/// main-branch versions reopen as a pinned tab, branch versions are only
/// described.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckoutSummary {
    /// `None` is the main branch.
    pub branch: Option<String>,
    pub version: u64,
}

#[async_trait::async_trait]
pub trait LanceRefsBackend: Send + Sync + 'static {
    async fn list_refs(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<DatasetRefs>;

    async fn create_tag(
        &self,
        table: &str,
        name: &str,
        target: RefSelector,
        cancellation: CancellationToken,
    ) -> ManagementResult<TagInfo>;

    async fn delete_tag(
        &self,
        table: &str,
        name: &str,
        expected_version: u64,
        cancellation: CancellationToken,
    ) -> ManagementResult<()>;

    async fn create_branch(
        &self,
        table: &str,
        name: &str,
        from: RefSelector,
        cancellation: CancellationToken,
    ) -> ManagementResult<BranchInfo>;

    async fn delete_branch(
        &self,
        table: &str,
        name: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<()>;

    async fn checkout(
        &self,
        table: &str,
        reference: RefSelector,
        cancellation: CancellationToken,
    ) -> ManagementResult<CheckoutSummary>;

    async fn create_experiment_branch(
        &self,
        table: &str,
        name: &str,
        version: u64,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExperimentTarget>;

    async fn create_disposable_copy(
        &self,
        table: &str,
        source: RefSelector,
        destination: PathBuf,
        cancellation: CancellationToken,
    ) -> ManagementResult<DisposableCopy>;
}

pub type SharedRefsBackend = Arc<dyn LanceRefsBackend>;

pub struct NativeRefsBackend {
    profile: ConnectionProfile,
    writable: tokio::sync::Mutex<Option<LanceAdapter>>,
}

impl NativeRefsBackend {
    pub fn new(profile: ConnectionProfile) -> Self {
        Self {
            profile,
            writable: tokio::sync::Mutex::new(None),
        }
    }

    async fn reader(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        open_read_adapter(&self.profile, cancellation).await
    }

    async fn writer(&self, cancellation: &CancellationToken) -> ManagementResult<LanceAdapter> {
        cached_writable_adapter(&self.writable, &self.profile, cancellation).await
    }
}

#[async_trait::async_trait]
impl LanceRefsBackend for NativeRefsBackend {
    async fn list_refs(
        &self,
        table: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<DatasetRefs> {
        self.reader(&cancellation)
            .await?
            .list_refs(table, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn create_tag(
        &self,
        table: &str,
        name: &str,
        target: RefSelector,
        cancellation: CancellationToken,
    ) -> ManagementResult<TagInfo> {
        self.writer(&cancellation)
            .await?
            .create_tag(table, name, target, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn delete_tag(
        &self,
        table: &str,
        name: &str,
        expected_version: u64,
        cancellation: CancellationToken,
    ) -> ManagementResult<()> {
        self.writer(&cancellation)
            .await?
            .delete_tag(table, name, expected_version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn create_branch(
        &self,
        table: &str,
        name: &str,
        from: RefSelector,
        cancellation: CancellationToken,
    ) -> ManagementResult<BranchInfo> {
        self.writer(&cancellation)
            .await?
            .create_branch(table, name, from, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn delete_branch(
        &self,
        table: &str,
        name: &str,
        cancellation: CancellationToken,
    ) -> ManagementResult<()> {
        self.writer(&cancellation)
            .await?
            .delete_branch(table, name, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn checkout(
        &self,
        table: &str,
        reference: RefSelector,
        cancellation: CancellationToken,
    ) -> ManagementResult<CheckoutSummary> {
        let checkout = self
            .reader(&cancellation)
            .await?
            .checkout_ref(table, reference, &cancellation)
            .await
            .map_err(ManagementError::from_lance)?;
        Ok(CheckoutSummary {
            branch: checkout.branch,
            version: checkout.version,
        })
    }

    async fn create_experiment_branch(
        &self,
        table: &str,
        name: &str,
        version: u64,
        cancellation: CancellationToken,
    ) -> ManagementResult<ExperimentTarget> {
        self.writer(&cancellation)
            .await?
            .create_experiment_branch(table, name, version, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }

    async fn create_disposable_copy(
        &self,
        table: &str,
        source: RefSelector,
        destination: PathBuf,
        cancellation: CancellationToken,
    ) -> ManagementResult<DisposableCopy> {
        self.writer(&cancellation)
            .await?
            .create_disposable_copy(table, source, &destination, &cancellation)
            .await
            .map_err(ManagementError::from_lance)
    }
}
